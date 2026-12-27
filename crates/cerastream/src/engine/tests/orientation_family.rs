//! One camera with two formats. Read what its source sends after each Apply, not
//! what the settings say it should send.
use super::super::super::recorded_camera::{replaying, TICK};
use super::matrix::pad;
use super::*;
use cerastream_core::sources::{DELIVERABLE_FILTER_SIGNAL, UVC_SOURCE_FACTORY};

const JPEG: &str = "image/jpeg";
const AVC: &str = "video/x-h264";
static AVC_MODES: OnceLock<Vec<Recording>> = OnceLock::new();
/// The next H.264 open fails, as on a camera that refuses the mode.
static REFUSE: AtomicBool = AtomicBool::new(false);
/// A size the H.264 source links at, but which the camera lacks and refuses once it is opened.
static AVC_LACKS: OnceLock<(u32, u32)> = OnceLock::new();

#[path = "backup_format.rs"]
mod backup_format;

mod uvc {
    use super::*;
    use gstreamer::glib::subclass::Signal;

    #[derive(Default)]
    pub struct Camera;
    #[glib::object_subclass]
    impl ObjectSubclass for Camera {
        const NAME: &'static str = "CerastreamDualFormatUvcSource";
        type Type = super::Uvc;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Camera {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPS.get_or_init(|| vec![glib::ParamSpecString::builder("index").build()])
        }
        fn set_property(&self, _: usize, _: &glib::Value, _: &glib::ParamSpec) {}
        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            None::<String>.to_value()
        }
        /// The plugin's verdict: this camera delivers every mode it advertises.
        fn signals() -> &'static [Signal] {
            static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
            SIGNALS.get_or_init(|| {
                vec![Signal::builder(DELIVERABLE_FILTER_SIGNAL)
                    .param_types([
                        gst::Caps::static_type(),
                        u32::static_type(),
                        u32::static_type(),
                    ])
                    .return_type::<gst::Caps>()
                    .run_last()
                    .action()
                    .class_handler(|args| Some(args[1].clone()))
                    .build()]
            })
        }
        fn constructed(&self) {
            self.parent_constructed();
            let bin = self.obj();
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            let tick = gst::ElementFactory::make("capsfilter")
                .property_from_str("caps", TICK)
                .build()
                .unwrap();
            let encoder = replaying(AVC_MODES.get().unwrap().clone(), false);
            bin.add_many([&source, &tick, &encoder]).unwrap();
            gst::Element::link_many([&source, &tick, &encoder]).unwrap();
            let pad = gst::GhostPad::from_template_with_target(
                &bin.pad_template("src").unwrap(),
                &encoder.static_pad("src").unwrap(),
            )
            .unwrap();
            bin.add_pad(&pad).unwrap();
        }
    }
    impl GstObjectImpl for Camera {}
    impl ElementImpl for Camera {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static T: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
            T.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &AVC.parse::<gst::Caps>().unwrap(),
                )
                .unwrap()]
            })
        }
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToPaused
                && (REFUSE.swap(false, Ordering::SeqCst) || self.lacks_the_size())
            {
                return Err(gst::StateChangeError);
            }
            self.parent_change_state(step)
        }
    }
    impl BinImpl for Camera {}
    impl Camera {
        fn lacks_the_size(&self) -> bool {
            let peer = self.obj().static_pad("src").and_then(|pad| pad.peer());
            let asked = peer.map(|pad| pad.query_caps(None));
            AVC_LACKS.get().zip(asked).is_some_and(|((w, h), caps)| {
                let is = |name, size| {
                    let own = caps.structure(0).and_then(|own| own.get::<i32>(name).ok());
                    own.is_some_and(|own| own.unsigned_abs() == size)
                };
                is("width", *w) && is("height", *h)
            })
        }
    }
}
glib::wrapper! {
    pub struct Uvc(ObjectSubclass<uvc::Camera>) @extends gst::Bin,gst::Element,gst::Object;
}

/// A camera that offers both directions in MJPEG and in H.264, its default format.
fn dual_format(avc: [(u32, u32); 2]) -> DiscoveredDevice {
    let rows = [(JPEG, BOTH), (AVC, avc)]
        .into_iter()
        .flat_map(|(media, sizes)| {
            sizes.map(|(w, h)| CapsEntry::new(media).dims(w, h).framerate("30/1"))
        })
        .collect();
    let mut camera = DiscoveredDevice::video("front", "front").with_caps_entries(rows);
    camera.serial = Some("serial-A".into());
    camera.platform_hints.vendor_id = Some("2ca3".into());
    camera.platform_hints.product_id = Some("0023".into());
    camera
}

pub(super) fn rig(fixture: &Fixture, avc: [(u32, u32); 2]) -> Arc<Engine> {
    gst::Element::register(
        None,
        UVC_SOURCE_FACTORY,
        gst::Rank::PRIMARY,
        Uvc::static_type(),
    )
    .unwrap();
    recordings();
    let encode = |(w, h)| {
        record(
            &format!(
                "video/x-raw,format=I420,width={w},height={h},framerate=30/1 ! x264enc \
                 tune=zerolatency speed-preset=ultrafast key-int-max=1 ! \
                 video/x-h264,stream-format=byte-stream,alignment=au"
            ),
            1,
        )
    };
    let lacks = AVC_LACKS.get().copied();
    let modes = avc.into_iter().chain(lacks).map(encode).collect();
    AVC_MODES.set(modes).unwrap();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(dual_format(avc));
    Arc::new(engine)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_picked_camera_has_the_size_and_format_set_together() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    REAR.set((1280, 720)).unwrap();
    let rear = device("rear", "serial-B", &[(1280, 720)]);
    let both = || registry_with_devices(vec![dual_format(BOTH), rear.clone()]);
    *engine.device_registry_guard() = both();
    let choice = json!({"pipeline":"auto","input_mode":"mjpeg","picture_shape":null});
    launch_as(&engine, choice).await;
    check_output(&engine, "front", (1920, 1080), "1920x1080").await;
    *engine.device_registry_guard() = registry_with(rear.clone());
    engine.capture_rebind_tick();
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(6));
    crate::engine::tests::live_apply_camera_return::run_pending(&engine).await;
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    *engine.device_registry_guard() = both();
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while pad(&engine, "front").is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picked camera opened beside the backup");
    for (mode, phase) in [
        ("uvc_h265", ConfigChangePhase::Reverted),
        ("uvc_h264", ConfigChangePhase::Applied),
    ] {
        let delta = json!({"resolution":"1920x1080","input_mode":mode});
        let result = engine
            .change_config(serde_json::from_value(delta).unwrap())
            .await
            .unwrap();
        assert_eq!(result.phase, phase, "{mode}: {result:?}");
        if phase == ConfigChangePhase::Reverted {
            check_output(&engine, "rear", (1280, 720), "1280x720").await;
        }
    }
    check_output(&engine, "front", (1920, 1080), "1920x1080").await;
    assert_eq!(pad(&engine, "front").unwrap().0, AVC);
    assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
    engine.stop(None).await.unwrap();
}

async fn start_in_jpeg(engine: &Arc<Engine>, direction: &str) {
    launch_as(
        engine,
        json!({"pipeline":"auto","input_mode":"mjpeg","source_orientation":direction}),
    )
    .await;
}

async fn expect_source(
    engine: &Engine,
    size: (u32, u32),
    steps: &[(&str, serde_json::Value, ConfigChangePhase, &str)],
) {
    for (case, delta, phase, media) in steps {
        let result = engine
            .change_config(serde_json::from_value(delta.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(result.phase, *phase, "{case}: {result:?}");
        let (actual, w, h, _) = pad(engine, "front").unwrap();
        let actual = (actual.as_str(), w.unsigned_abs(), h.unsigned_abs());
        assert_eq!(actual, (*media, size.0, size.1), "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_the_format_reopens_the_camera_in_its_default_format() {
    use ConfigChangePhase::Applied;
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    for (direction, size) in [("landscape", (1920, 1080)), ("portrait", (1080, 1920))] {
        for clear in [
            json!({"input_mode":null}),
            json!({"input_mode":null,"picture_shape":"match-feed"}),
        ] {
            start_in_jpeg(&engine, direction).await;
            let steps = [
                ("omitted", json!({"framerate":30}), Applied, JPEG),
                ("cleared", clear, Applied, AVC),
                ("omitted after", json!({"framerate":30}), Applied, AVC),
            ];
            expect_source(&engine, size, &steps).await;
            engine.stop(None).await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_default_format_rolls_back_to_the_running_one() {
    use ConfigChangePhase::{Applied, Reverted};
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    start_in_jpeg(&engine, "portrait").await;
    REFUSE.store(true, Ordering::SeqCst);
    let steps = [
        ("refused", json!({"input_mode":null}), Reverted, JPEG),
        ("omitted after", json!({"framerate":30}), Applied, JPEG),
        ("cleared", json!({"input_mode":null}), Applied, AVC),
    ];
    expect_source(&engine, (1080, 1920), &steps).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_format_cleared_on_the_test_pattern_does_not_come_back_with_the_camera() {
    use ConfigChangePhase::Applied;
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    REAR.set((1280, 720)).unwrap();
    let rear = device("rear", "serial-B", &[(1280, 720)]);
    *engine.device_registry_guard() = registry_with_devices(vec![dual_format(BOTH), rear]);
    for through_rear in [false, true] {
        clear_on_the_test_pattern(&engine).await;
        if through_rear {
            apply(&engine, json!({"pipeline":"auto","input_id":"rear"})).await;
            check(&engine, "rear", (1280, 720)).await;
        }
        let back = json!({"pipeline":"auto","input_id":"front"});
        expect_source(&engine, (1080, 1920), &[("back", back, Applied, AVC)]).await;
        engine.stop(None).await.unwrap();
    }
}

async fn clear_on_the_test_pattern(engine: &Arc<Engine>) {
    start_in_jpeg(engine, "portrait").await;
    apply(engine, json!({"framerate":30})).await;
    apply(
        engine,
        json!({"pipeline":"test","input_id":null,"input_mode":null}),
    )
    .await;
}

/// No Apply selects the camera again: it is a backup, and `switch-input` picks it.
/// Its H.264 has no MJPEG size, so neither the old format nor the old size can pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cleared_format_does_not_come_back_on_the_backup_feed() {
    if !isolated() {
        return;
    }
    let avc = [(720, 1280), (1280, 720)];
    let fixture = Fixture::new();
    let engine = rig(&fixture, avc);
    REAR.set((1280, 720)).unwrap();
    let rear = device("rear", "serial-B", &[(1280, 720)]);
    let both = || registry_with_devices(vec![dual_format(avc), rear.clone()]);
    for pipeline in ["auto", "v4l_mjpeg"] {
        for unplugged in [false, true] {
            let case = format!("{pipeline} unplugged={unplugged}");
            *engine.device_registry_guard() = both();
            clear_on_the_test_pattern(&engine).await;
            if unplugged {
                *engine.device_registry_guard() = registry_with(rear.clone());
            }
            apply(&engine, json!({"pipeline":pipeline,"input_id":"rear"})).await;
            check(&engine, "rear", (1280, 720)).await;
            if unplugged {
                assert!(pad(&engine, "front").is_none(), "{case}");
                *engine.device_registry_guard() = both();
                engine.capture_rebind_tick();
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                while pad(&engine, "front").is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the backup camera opened");
            switch(&engine, "front").await;
            let (media, w, h, _) = pad(&engine, "front").unwrap();
            assert_eq!((media.as_str(), w, h), (AVC, 720, 1280), "{case}");
            check(&engine, "front", (720, 1280)).await;
            let shape = json!({"picture_shape":"widescreen"});
            let steps = [(case.as_str(), shape, ConfigChangePhase::Applied, AVC)];
            expect_source(&engine, (720, 1280), &steps).await;
            engine.stop(None).await.unwrap();
        }
    }
}
