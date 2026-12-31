//! One camera with two formats. Read what its source sends after each Apply, not
//! what the settings say it should send.
use super::super::super::recorded_camera::{replaying, TICK};
use super::matrix::pad;
use super::*;
use crate::engine::capture_rebind::bus_error::capture_leg_id_from_element_name;
use cerastream_core::sources::{DELIVERABLE_FILTER_SIGNAL, UVC_SOURCE_FACTORY};

const JPEG: &str = "image/jpeg";
const AVC: &str = "video/x-h264";
static AVC_MODES: OnceLock<Vec<Recording>> = OnceLock::new();
static LIVE_REAR: AtomicBool = AtomicBool::new(false);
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
            // Replay matches by dimensions alone. These two modes need distinct
            // H.264 timing at the same size, including during the GOP probe.
            let (raw, encoder) = if LIVE_REAR.load(Ordering::SeqCst) || camera_pictures::tagged() {
                let encoder = gst::ElementFactory::make("x264enc")
                    .property_from_str("tune", "zerolatency")
                    .property_from_str("speed-preset", "ultrafast")
                    .property("key-int-max", 5u32)
                    .property("threads", 2u32)
                    .property("byte-stream", true)
                    .build()
                    .unwrap();
                if camera_pictures::tagged() {
                    camera_pictures::mark_avc(&encoder);
                    ("video/x-raw,format=I420,width=1920,height=1080,pixel-aspect-ratio=1/1,framerate=30/1;video/x-raw,format=I420,width=1080,height=1920,pixel-aspect-ratio=1/1,framerate=30/1", encoder)
                } else {
                    (
                    "video/x-raw,format=I420,width=1280,height=720,pixel-aspect-ratio=1/1,framerate=(fraction){30/1,25/1}",
                    encoder,
                )
                }
            } else {
                (TICK, replaying(AVC_MODES.get().unwrap().clone(), false))
            };
            let raw = if measured::DELIVERY.get().is_some() {
                measured::FULL
            } else {
                raw
            };
            let tick = gst::ElementFactory::make("capsfilter")
                .property_from_str("caps", raw)
                .build()
                .unwrap();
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
            if step == gst::StateChange::NullToReady {
                measured::observe(self.obj().upcast_ref());
                let name = self.obj().name();
                if let Some(id) = capture_leg_id_from_element_name(&name) {
                    if !opens(id) {
                        gst::element_imp_error!(
                            self,
                            gst::ResourceError::NotFound,
                            ["{id} is gone"]
                        );
                        return Err(gst::StateChangeError);
                    }
                    can_fall_silent(self.obj().upcast_ref(), id);
                }
            }
            if step == gst::StateChange::ReadyToPaused
                && (REFUSE.swap(false, Ordering::SeqCst) || self.lacks_the_size())
            {
                return Err(gst::StateChangeError);
            }
            if step == gst::StateChange::ReadyToNull {
                if let Some(id) = capture_leg_id_from_element_name(&self.obj().name()) {
                    closes(id);
                }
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
pub(super) fn dual_format(avc: [(u32, u32); 2]) -> DiscoveredDevice {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_edit_during_main_loss_keeps_the_jpeg_inset_and_restores_h264() {
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    use crate::engine::composition::{READY_TRIAL_SPEC, SOFTWARE_COMPOSITOR};
    use crate::engine::tests::live_apply_camera_return::run_pending;
    use cerastream_core::graph::spec::ElementSpec;

    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    SOFTWARE_COMPOSITOR.store(true, Ordering::SeqCst);
    let trial = ElementSpec::new("compositor");
    READY_TRIAL_SPEC
        .lock()
        .push((Arc::as_ptr(&engine) as usize, trial));
    REAR.set((1280, 720)).unwrap();
    let rear = device("rear", "serial-B", &[(1280, 720)]);
    let both = || registry_with_devices(vec![dual_format(BOTH), rear.clone()]);
    *engine.device_registry_guard() = both();
    let choice = json!({
        "pipeline":"auto","input_mode":"uvc_h264","picture_shape":null,
        "failover_rate_policy":"retime",
        "composition":{"secondary_input_id":"rear","layout":"pip-top-right"}
    });
    launch_as(&engine, choice).await;
    let check_pair = |rate| {
        let fps = gst::Fraction::new(30, 1);
        assert_eq!(pad(&engine, "front"), Some((AVC.into(), 1920, 1080, fps)));
        assert_eq!(pad(&engine, "rear"), Some((JPEG.into(), 1280, 720, fps)));
        check_program(&engine, "1920x1080", rate);
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let layout = session.composition.as_ref().unwrap();
        assert!(!layout.is_down());
        assert_eq!(session.active, "front");
        assert_eq!(layout.primary_input_id, "front");
        assert_eq!(layout.secondary_input_id, "rear");
    };
    check_pair(30);

    // A held libuvc source can outlive its discovery row.
    let source = {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        let front = legs.iter().find(|leg| leg.id == "front").unwrap();
        front.elements[0].clone()
    };
    *engine.device_registry_guard() = registry_with(rear.clone());
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "read failed");
    drop(source);
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(session.composition.as_ref().unwrap().is_down());
        assert!(inner.intent.pending.is_none());
    }
    let delta = serde_json::from_value(json!({"framerate":25})).unwrap();
    let result = engine.change_config(delta).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    check_jpeg(&engine, "rear", (1280, 720), "1920x1080", 25).await;
    assert!(pad(&engine, "front").is_none());
    assert!(engine.inner.lock().covering_layout());

    *engine.device_registry_guard() = both();
    engine.settled_rebind_tick();
    own_size::after_a_while(&engine);
    engine.composition_suspend_tick();
    run_pending(&engine).await;
    check_pair(25);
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

async fn prove_rear_can_pass(engine: &Arc<Engine>) {
    let choice = json!({
        "pipeline":"auto","input_id":"rear","codec":"h264","video_passthrough":"on",
        "picture_shape":null,"resolution":null,"framerate":25
    });
    launch_as(engine, choice).await;
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "rear");
        assert!(session.is_passthrough(), "{:?}", session.active_encode());
        assert_eq!(session.gop_probe_outcome, "eligible");
        assert!(session.gop_probe_ms.is_some());
        assert_eq!(session.encode_resolution, "1280x720");
        assert_eq!(session.encode_framerate, 25.0);
        let source = session
            .pipeline
            .children()
            .into_iter()
            .find(|e| e.is::<Uvc>())
            .unwrap();
        let caps = source.static_pad("src").unwrap().current_caps().unwrap();
        let row = caps.structure(0).unwrap();
        assert_eq!(row.name(), AVC);
        assert_eq!(
            row.get::<gst::Fraction>("pixel-aspect-ratio").unwrap(),
            gst::Fraction::new(1, 1)
        );
        assert_eq!(
            crate::engine::probe::caps_mode(&caps),
            Some((1280, 720, 25.0))
        );
        eprintln!(
            "fresh rear passed through: {caps}, probe {:?} ms",
            session.gop_probe_ms
        );
    }
    engine.stop(None).await.unwrap();
}

async fn retime_on_smaller_avc(passthrough: &str, switched: bool) {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    LIVE_REAR.store(true, Ordering::SeqCst);
    OWN.set(&[(1920, 1080)]).unwrap();
    let engine = rig(&fixture, BOTH);
    let front = device("front", "serial-A", &[(1920, 1080)]);
    let mut rear =
        DiscoveredDevice::video("rear", "rear").with_caps_entries(vec![CapsEntry::new(AVC)
            .dims(1280, 720)
            .framerate("30/1")
            .framerate("25/1")]);
    rear.serial = Some("serial-B".into());
    *engine.device_registry_guard() = registry_with_devices(vec![front, rear]);
    prove_rear_can_pass(&engine).await;

    let choice = json!({
        "pipeline":"auto","input_id":"front","codec":"h264","video_passthrough":passthrough,
        "picture_shape":null,"resolution":null,"framerate":30
    });
    launch_as(&engine, choice).await;
    let stream = engine.inner.lock().current_stream().unwrap();
    let active = || {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .active_encode()
    };
    let before = active();
    assert_eq!(before.active_input.as_deref(), Some("front"));
    assert_eq!(before.passthrough, Some(false));
    assert_eq!(before.codec, "h264");
    let thirty = gst::Fraction::new(30, 1);
    assert_eq!(
        pad(&engine, "front"),
        Some((JPEG.into(), 1920, 1080, thirty))
    );
    check_program(&engine, "1920x1080", 30);
    let delta = if switched {
        switch(&engine, "rear").await;
        assert_eq!(active().active_input.as_deref(), Some("rear"));
        assert_eq!(pad(&engine, "rear"), Some((AVC.into(), 1280, 720, thirty)));
        check_program(&engine, "1920x1080", 30);
        json!({"framerate":25})
    } else {
        json!({"input_id":"rear","framerate":25})
    };
    let result = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    let after = active();
    assert_eq!(after.active_input.as_deref(), Some("rear"));
    assert_eq!(after.passthrough, Some(false), "{after:?}");
    let reason = if passthrough == "on" {
        "caps-change"
    } else {
        "passthrough-off"
    };
    assert_eq!(after.route_reason.as_deref(), Some(reason), "{after:?}");
    assert_eq!(
        pad(&engine, "rear"),
        Some((AVC.into(), 1280, 720, gst::Fraction::new(25, 1)))
    );
    check_program(&engine, "1920x1080", 25);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picking_eligible_avc_with_passthrough_on_keeps_the_encoded_size() {
    retime_on_smaller_avc("on", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picking_eligible_avc_with_passthrough_off_keeps_the_encoded_size() {
    retime_on_smaller_avc("off", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiming_switched_avc_with_passthrough_on_keeps_the_encoded_size() {
    retime_on_smaller_avc("on", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiming_switched_avc_with_passthrough_off_keeps_the_encoded_size() {
    retime_on_smaller_avc("off", true).await;
}

mod measured {
    use super::*;

    type Mode = (i32, i32, i32);
    const PROGRAM: Mode = (1920, 1080, 25);
    pub(super) const FULL: &str =
        "video/x-raw,format=I420,width=1920,height=1080,pixel-aspect-ratio=1/1,framerate=25/1";
    pub(super) static DELIVERY: OnceLock<Mode> = OnceLock::new();
    static SEEN: OnceLock<(gst::Caps, gst::Caps, gst::Caps)> = OnceLock::new();

    // Only the direct-mode probe gets the contrary camera response. The
    // program reopens normally at its explicitly negotiated source mode.
    pub(super) fn observe(camera: &gst::Bin) {
        let Some(&(w, h, fps)) = DELIVERY.get() else {
            return;
        };
        let graph = camera.parent().and_then(|p| p.downcast::<gst::Bin>().ok());
        let Some(sink) = graph.and_then(|g| g.by_name("gop_probe_sink")) else {
            return;
        };
        let source = camera.static_pad("src").unwrap();
        let filter = source.peer().unwrap().parent_element().unwrap();
        let request = filter.property::<gst::Caps>("caps");
        if fps != 25 {
            // A strict 25/1 filter would fail negotiation before the guard
            // could observe a camera that ignores the requested interval.
            filter.set_property_from_str("caps", AVC);
        }
        let raw = camera
            .children()
            .into_iter()
            .find(|e| e.factory().is_some_and(|f| f.name() == "capsfilter"))
            .unwrap();
        let caps = format!(
            "video/x-raw,format=I420,width={w},height={h},pixel-aspect-ratio=1/1,framerate={fps}/1"
        );
        raw.set_property_from_str("caps", &caps);
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let keyframe = info.buffer().is_some_and(|b| {
                    b.pts().is_some() && !b.flags().contains(gst::BufferFlags::DELTA_UNIT)
                });
                if !keyframe {
                    return gst::PadProbeReturn::Ok;
                }
                if let Some((sent, measured)) = source.current_caps().zip(pad.current_caps()) {
                    SEEN.get_or_init(|| (request.clone(), sent, measured));
                }
                gst::PadProbeReturn::Remove
            })
            .unwrap();
    }

    fn check(caps: &gst::CapsRef, (w, h, rate): Mode) {
        assert!(caps.is_fixed(), "{caps}");
        let row = caps.structure(0).unwrap();
        assert_eq!(row.name(), AVC);
        assert_eq!(row.get::<i32>("width").unwrap(), w);
        assert_eq!(row.get::<i32>("height").unwrap(), h);
        let fraction = |key| row.get::<gst::Fraction>(key).unwrap();
        assert_eq!(fraction("framerate"), gst::Fraction::new(rate, 1));
        assert_eq!(fraction("pixel-aspect-ratio"), gst::Fraction::new(1, 1));
    }

    async fn apply_rear(delivered: Mode) {
        if !isolated() {
            return;
        }
        let fixture = Fixture::new();
        OWN.set(&[(1920, 1080)]).unwrap();
        let engine = rig(&fixture, BOTH);
        let front = device("front", "serial-A", &[(1920, 1080)]);
        *engine.device_registry_guard() = registry_with(front.clone());
        let choice = json!({
            "pipeline":"auto","codec":"h264","video_passthrough":"on",
            "resolution":null,"picture_shape":null,"framerate":30
        });
        launch_as(&engine, choice).await;
        let stream = engine.inner.lock().current_stream().unwrap();
        let good = engine.known_good_confirmed().unwrap();
        assert_eq!(good.input_id.as_deref(), Some("front"));
        assert_eq!(good.resolution, None);
        let thirty = gst::Fraction::new(30, 1);
        assert_eq!(
            pad(&engine, "front"),
            Some((JPEG.into(), 1920, 1080, thirty))
        );
        check_program(&engine, "1920x1080", 30);

        LIVE_REAR.store(true, Ordering::SeqCst);
        DELIVERY.set(delivered).unwrap();
        let offer = CapsEntry::new(AVC).dims(1920, 1080).framerate("25/1");
        let mut rear = DiscoveredDevice::video("rear", "rear").with_caps_entries(vec![offer]);
        rear.serial = Some("serial-B".into());
        *engine.device_registry_guard() = registry_with_devices(vec![front, rear]);
        let delta = serde_json::from_value(json!({"input_id":"rear","framerate":25})).unwrap();
        let result = engine.change_config(delta).await.unwrap();
        let (request, source, probe) = SEEN.get().expect("keyframe at the actual GOP sink");
        let asked = "video/x-h264,framerate=25/1".parse::<gst::Caps>().unwrap();
        assert_eq!(request, &asked);
        check(source, delivered);
        check(probe, delivered);
        assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
        let direct = delivered == PROGRAM;
        {
            let inner = engine.inner.lock();
            assert_eq!(inner.current_stream(), Some(stream));
            let session = inner.session.as_ref().unwrap();
            assert_eq!(session.active, "rear");
            assert!(session.gop_probe_ms.is_some());
            let outcome = if direct { "eligible" } else { "ineligible" };
            assert_eq!(session.gop_probe_outcome, outcome);
            assert_eq!(session.is_passthrough(), direct);
            let mux = session.pipeline.by_name("mux").unwrap();
            let caps = mux
                .sink_pads()
                .into_iter()
                .filter_map(|p| p.current_caps())
                .find(|c| c.structure(0).is_some_and(|s| s.name() == AVC))
                .unwrap();
            check(&caps, PROGRAM);
            if direct {
                assert!(session.encoder.is_none());
                let source = session
                    .pipeline
                    .children()
                    .into_iter()
                    .find(|e| e.is::<Uvc>())
                    .unwrap();
                let caps = source.static_pad("src").unwrap().current_caps().unwrap();
                check(&caps, PROGRAM);
            } else {
                assert_eq!(session.transcode_reason, Some("caps-change"));
            }
        }
        if !direct {
            let fps = gst::Fraction::new(25, 1);
            assert_eq!(pad(&engine, "rear"), Some((AVC.into(), 1920, 1080, fps)));
            check_program(&engine, "1920x1080", 25);
        }
        engine.stop(None).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn advertised_full_hd_but_measured_720p25_transcodes() {
        apply_rear((1280, 720, 25)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn advertised_25_but_measured_1080p30_transcodes() {
        apply_rear((1920, 1080, 30)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn measured_1080p25_matches_and_passes_through() {
        apply_rear(PROGRAM).await;
    }
}
