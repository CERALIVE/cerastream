//! A Start asked to pass a camera through opens it twice: the GOP probe measures
//! its keyframe interval, then the stream uses it. No test ran that probe, so
//! nothing showed that it never found its own sink and answered "unknown" for
//! every camera. Nor that its open takes the camera out of discovery: libuvc
//! detaches `uvcvideo`, the v4l2 node goes and the row with it, and neither is
//! back by the time the rest of the Start looks the camera up.

use super::passthrough_start::uvc_start;
use super::recorded_camera::{record, replaying, Recording, TICK};
use super::*;
use gstreamer::glib;
use gstreamer::subclass::prelude::*;

use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
use crate::engine::capture_resilience_tests::realize_fake_playable;
use crate::engine::mic_routes::{tests::Fixture, CaptureRelease};
use crate::engine::passthrough_suspend::RESUME_STABLE_DWELL_MS;
use crate::engine::probe::probe_gop;
use crate::engine::STANDBY_LEG_ID;

#[path = "delayed_pcr.rs"]
mod delayed_pcr;

#[path = "passthrough_break.rs"]
mod passthrough_break;

/// What the next `libuvch264src` delivers, by default 640x360 at 30 fps.
struct Stand {
    raw_caps: Option<String>,
    request: Option<gst::Caps>,
    encoder: &'static str,
    keyframe_every: u32,
    live: bool,
    /// The discovery row its open removes.
    row: Option<(Arc<std::sync::Mutex<DeviceRegistry>>, String)>,
    /// The row discovery lists once it is closed again.
    returns_as: Option<DiscoveredDevice>,
    /// It is unplugged: opening it fails.
    gone: bool,
    /// Pictures encoded before the test, sent at the camera's pace.
    recorded: Option<Recording>,
}

static CAMERA: parking_lot::Mutex<Option<Stand>> = parking_lot::Mutex::new(None);

#[path = "match_feed.rs"]
mod match_feed;

mod camera {
    use super::*;

    #[derive(Default)]
    pub struct Camera;

    #[glib::object_subclass]
    impl ObjectSubclass for Camera {
        const NAME: &'static str = "CerastreamProbedUvcCamera";
        type Type = super::UvcCamera;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Camera {
        /// The selector of a camera with USB IDs. One stand-in answers to them all.
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                std::sync::OnceLock::new();
            PROPERTIES.get_or_init(|| vec![glib::ParamSpecString::builder("index").build()])
        }
        fn set_property(&self, _: usize, _: &glib::Value, _: &glib::ParamSpec) {}
        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            None::<String>.to_value()
        }

        fn constructed(&self) {
            self.parent_constructed();
            let stand = CAMERA.lock();
            let stand = stand.as_ref().expect("a camera is set up");
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", stand.live)
                .build()
                .unwrap();
            let (caps, encoder) = match &stand.recorded {
                Some(recording) => (TICK, replaying(vec![recording.clone()], false)),
                None => (
                    stand
                        .raw_caps
                        .as_deref()
                        .unwrap_or("video/x-raw,format=I420,width=640,height=360,framerate=30/1"),
                    gst::ElementFactory::make(stand.encoder)
                        .property_from_str("tune", "zerolatency")
                        .property_from_str("speed-preset", "ultrafast")
                        .property_from_str("key-int-max", &stand.keyframe_every.to_string())
                        .property_from_str("option-string", "scenecut=0")
                        .build()
                        .unwrap(),
                ),
            };
            let raw = gst::ElementFactory::make("capsfilter")
                .property_from_str("caps", caps)
                .build()
                .unwrap();
            let chain = [&source, &raw, &encoder];
            let bin = self.obj();
            bin.add_many(chain).unwrap();
            gst::Element::link_many(chain).unwrap();
            let pad = gst::GhostPad::from_template_with_target(
                &bin.pad_template("src").unwrap(),
                &encoder.static_pad("src").unwrap(),
            )
            .unwrap();
            match_feed::silence(&pad);
            delayed_pcr::pace(&pad);
            bin.add_pad(&pad).unwrap();
        }
    }
    impl GstObjectImpl for Camera {}
    impl ElementImpl for Camera {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: std::sync::OnceLock<Vec<gst::PadTemplate>> =
                std::sync::OnceLock::new();
            TEMPLATES.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &"video/x-h264; video/x-h265".parse::<gst::Caps>().unwrap(),
                )
                .unwrap()]
            })
        }

        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            match_feed::observe(step);
            if step == gst::StateChange::ReadyToPaused {
                let mut stand = CAMERA.lock();
                let stand = stand.as_mut().unwrap();
                stand.request = self
                    .obj()
                    .static_pad("src")
                    .and_then(|p| p.peer())
                    .and_then(|p| p.parent_element())
                    .filter(|e| e.factory().is_some_and(|f| f.name() == "capsfilter"))
                    .map(|e| e.property("caps"));
                if stand.gone {
                    return Err(gst::StateChangeError);
                }
                if let Some((registry, id)) = &stand.row {
                    let mut registry = registry.lock().unwrap();
                    let now = Instant::now();
                    registry.observe_removed(id, now);
                    registry.flush(now);
                }
            }
            let done = self.parent_change_state(step);
            if step == gst::StateChange::PausedToReady {
                let stand = CAMERA.lock();
                let stand = stand.as_ref().unwrap();
                if let (Some((registry, _)), Some(row)) = (&stand.row, &stand.returns_as) {
                    let mut registry = registry.lock().unwrap();
                    let now = Instant::now();
                    registry.observe_video(row.clone(), now);
                    registry.flush(now);
                }
            }
            done
        }
    }
    impl BinImpl for Camera {}
}

glib::wrapper! {
    pub struct UvcCamera(ObjectSubclass<camera::Camera>)
        @extends gst::Bin, gst::Element, gst::Object;
}

/// Whether this is the child that runs `test`. `libuvch264src` is registered for
/// the whole process, which `cargo test` shares between all tests.
fn in_own_process(test: &str) -> bool {
    const CHILD: &str = "CERASTREAM_PROBED_CAMERA_TEST";
    if std::env::var_os(CHILD).is_some() {
        gst::init().unwrap();
        gst::Element::register(
            None,
            "libuvch264src",
            gst::Rank::NONE,
            UvcCamera::static_type(),
        )
        .unwrap();
        return true;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Timestamps pace the probe, not the clock: nothing here waits for a GOP.
#[test]
fn the_probe_measures_the_keyframe_interval_of_the_camera_it_opens() {
    if !in_own_process("the_probe_measures_the_keyframe_interval_of_the_camera_it_opens") {
        return;
    }
    for (kind, encoder) in [(uvc_h264(), "x264enc"), (uvc_h265(), "x265enc")] {
        for (keyframe_every, eligible) in [(30, true), (60, true), (90, false)] {
            let building = CaptureRelease::building(Instant::now() + GOP_PROBE_MAX * 2, None);
            for owner in [None, Some(&building)] {
                *CAMERA.lock() = Some(Stand {
                    raw_caps: None,
                    request: None,
                    encoder,
                    keyframe_every,
                    live: false,
                    row: None,
                    returns_as: None,
                    gone: false,
                    recorded: None,
                });
                let probe = probe_gop(&kind, owner, None, None).expect("the probe runs");
                let case = format!("{encoder}, a keyframe every {keyframe_every} frames");
                match probe {
                    GopProbe::Eligible { mode, .. } if eligible => {
                        assert_eq!(mode, Some((640, 360, 30.0)), "{case}");
                    }
                    GopProbe::Ineligible { .. } if !eligible => {}
                    other => panic!("{case}: {other:?}"),
                }
            }
        }
    }
}

/// An engine with two cameras, "front" listed first, whose `opened` row discovery
/// drops as soon as the probe opens that camera.
fn two_cameras(fixture: &Fixture, opened: &str, keyframe_every: u32, live: bool) -> Engine {
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let cameras = ["front", "rear"].map(|id| DiscoveredDevice {
        id: id.into(),
        path: None,
        ..dual_codec_device()
    });
    *engine.device_registry_guard() = registry_with_devices(cameras.into());
    *CAMERA.lock() = Some(Stand {
        raw_caps: None,
        request: None,
        encoder: "x264enc",
        keyframe_every,
        live,
        row: Some((engine.device_registry(), opened.into())),
        returns_as: None,
        gone: false,
        recorded: None,
    });
    engine
}

fn started(engine: &Engine) -> ActiveEncode {
    engine
        .inner
        .lock()
        .session
        .as_ref()
        .expect("a live session")
        .active_encode()
}

fn listed(engine: &Engine) -> Vec<String> {
    engine
        .list_devices_with_dv_probe(|_| DvProbe::Unsupported)
        .devices
        .into_iter()
        .map(|device| device.input_id)
        .filter(|id| ["front", "rear"].contains(&id.as_str()))
        .collect()
}

/// The camera the operator picked, or the first one when they picked none.
const PICKS: [(Option<&str>, &str); 2] = [(Some("rear"), "rear"), (None, "front")];

#[test]
fn orientation_equal_match_passes_only_square_pixel_recording() {
    use crate::engine::capture::orientation::ExactMode;
    if !in_own_process("orientation_equal_match_passes_only_square_pixel_recording") {
        return;
    }
    for par in ["1/1", "4/3"] {
        let fixture = Fixture::new();
        let engine = two_cameras(&fixture, "front", 2, true);
        let mut params = start_params(Some("front"));
        params.picture_shape = Some(cerastream_ipc::messages::PictureShape::MatchFeed);
        params.locked_size = Some("640x360".into());
        CAMERA.lock().as_mut().unwrap().raw_caps = Some(format!(
            "video/x-raw,format=I420,width=640,height=360,framerate=30/1,pixel-aspect-ratio={par}"
        ));
        let mut resolved = resolve_session_encode(engine.platform, &params).unwrap();
        resolved.exact = Some(ExactMode {
            size: (640, 360),
            rate: (30, 1),
        });
        let decision = engine
            .resolve_passthrough_decision(&params, &resolved)
            .unwrap();
        if par == "1/1" {
            assert!(matches!(
                decision,
                PassthroughDecision::Passthrough {
                    mode: Some((640, 360, 30.0)),
                    ..
                }
            ));
        } else {
            assert!(matches!(
                decision,
                PassthroughDecision::Transcode {
                    log_reason: "caps-change",
                    ..
                }
            ));
        }
    }
}

#[test]
fn orientation_caps_change_includes_rate_only_and_implicit_widescreen() {
    use crate::engine::capture::orientation::ExactMode;
    use cerastream_ipc::messages::PictureShape::*;
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    for (shape, lock, size, fps, output) in [
        (None, None, (3840, 2160), 60.0, (3840, 2160)),
        (None, None, (1280, 720), 30.0, (1920, 1080)),
        (
            Some(Widescreen),
            Some("1920x1080"),
            (1280, 720),
            30.0,
            (1920, 1080),
        ),
        (
            Some(Widescreen),
            Some("1920x1080"),
            (1080, 1920),
            30.0,
            (1920, 1080),
        ),
        (
            Some(Vertical),
            Some("1080x1920"),
            (1920, 1080),
            30.0,
            (1080, 1920),
        ),
        (
            Some(MatchFeed),
            Some("1440x1080"),
            (1280, 720),
            30.0,
            (1440, 1080),
        ),
    ] {
        let mut params = start_params(Some("front"));
        params.resolution = Some(
            if fps == 60.0 {
                "3840x2160"
            } else {
                "1920x1080"
            }
            .into(),
        );
        params.framerate = Some(fps);
        params.picture_shape = shape;
        params.locked_size = lock.map(str::to_owned);
        let mut resolved = resolve_session_encode(engine.platform, &params).unwrap();
        resolved.exact = Some(ExactMode {
            size,
            rate: (30, 1),
        });
        let decision = engine
            .resolve_passthrough_decision(&params, &resolved)
            .unwrap();
        assert!(matches!(
            decision,
            PassthroughDecision::Transcode {
                log_reason: "caps-change",
                ..
            }
        ));
        assert_eq!(resolved.output.size, output);
        assert_eq!(f64::from(resolved.output.framerate.fps_int()), fps);
        assert_eq!(params.locked_size.as_deref(), lock);
    }
}

fn start_params(picked: Option<&str>) -> StartParams {
    let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
    params.input_id = picked.map(str::to_owned);
    params
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_passthrough_checks_measured_pixels() {
    use cerastream_ipc::messages::PictureShape::*;
    if !in_own_process("picture_shape_passthrough_checks_measured_pixels") {
        return;
    }
    for (shape, size, w, h, par, passes) in [
        (Widescreen, "1280x720", 640, 360, "1/1", true),
        (MatchFeed, "640x360", 640, 360, "1/1", true),
        (Vertical, "720x1280", 640, 360, "1/1", false),
        (MatchFeed, "1440x1080", 3840, 2160, "1/1", false),
        (MatchFeed, "640x360", 640, 360, "4/3", false),
    ] {
        let fixture = Fixture::new();
        let engine = two_cameras(&fixture, "front", 2, true);
        let caps = format!(
            "video/x-raw,format=I420,width={w},height={h},framerate=30/1,pixel-aspect-ratio={par}"
        );
        CAMERA.lock().as_mut().unwrap().raw_caps = Some(caps);
        engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
            realize_fake_playable(pipeline, switch, id, index).map(Some)
        }));
        let mut params = start_params(Some("front"));
        params.picture_shape = Some(shape);
        params.locked_size = Some(size.into());
        engine.start(params).await.unwrap();
        let encode = started(&engine);
        engine.stop(None).await.unwrap();
        assert_eq!(encode.passthrough, Some(passes), "{shape:?}: {encode:?}");
        eprintln!(
            "{shape:?} camera {w}x{h} PAR {par}, lock {size}: {:?}",
            encode.route_reason
        );
        if !passes {
            assert_eq!(encode.route_reason.as_deref(), Some("caps-change"));
            assert_eq!(encode.resolution, size);
        }
    }
}

#[path = "preview_resize.rs"]
mod preview_resize;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_passes_the_probed_camera_through_and_keeps_it_listed() {
    if !in_own_process("a_start_passes_the_probed_camera_through_and_keeps_it_listed") {
        return;
    }
    for (picked, camera) in PICKS {
        let fixture = Fixture::new();
        let engine = two_cameras(&fixture, camera, 10, true);
        engine
            .start(start_params(picked))
            .await
            .expect("the Start passes through");
        let encode = started(&engine);
        assert_eq!(
            (encode.passthrough, encode.gop_probe_outcome.as_deref()),
            (Some(true), Some("eligible")),
            "{encode:?}"
        );
        assert_eq!(encode.active_input.as_deref(), Some(camera));
        assert_eq!(encode.resolution, "640x360", "the camera's own mode");
        let streaming = listed(&engine);
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(streaming.len(), 2, "the live camera is not unplugged");
        assert!(
            !listed(&engine).iter().any(|id| id == camera),
            "once the stream ends only discovery says the camera is here"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_never_passes_through_a_camera_the_operator_did_not_pick() {
    if !in_own_process("a_start_never_passes_through_a_camera_the_operator_did_not_pick") {
        return;
    }
    let fixture = Fixture::new();
    let engine = two_cameras(&fixture, "front", 10, true);
    let refused = engine.start(start_params(Some("unplugged"))).await;
    assert!(
        matches!(&refused, Err(EngineError::DeviceNotFound(id)) if id == "unplugged"),
        "refused as a re-encoding Start is: {refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_sparse_keyframes_is_re_encoded_not_swapped_for_another() {
    if !in_own_process("a_camera_with_sparse_keyframes_is_re_encoded_not_swapped_for_another") {
        return;
    }
    for (picked, camera) in PICKS {
        let fixture = Fixture::new();
        let engine = two_cameras(&fixture, camera, 90, false);
        engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
            realize_fake_playable(pipeline, switch, id, index).map(Some)
        }));
        engine
            .start(start_params(picked))
            .await
            .expect("the Start re-encodes");
        let encode = started(&engine);
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(
            (encode.passthrough, encode.route_reason.as_deref()),
            (Some(false), Some("gop-too-long")),
            "{encode:?}"
        );
        assert_eq!(encode.active_input.as_deref(), Some(camera));
    }
}

/// A camera of the one model these tests use, as discovery lists it.
fn unit(id: &str, port: &str) -> DiscoveredDevice {
    let mut camera = DiscoveredDevice {
        id: id.into(),
        ..dual_codec_device()
    }
    .with_physical_group_id(port);
    camera.platform_hints.vendor_id = Some("2ca3".into());
    camera.platform_hints.product_id = Some("0023".into());
    camera
}

/// Discovery can list the closed camera again before the legs are built, under the
/// lowest free number. That is one camera, and the Start keeps the ID it was picked by.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probed_camera_listed_again_under_another_number_gets_one_leg() {
    if !in_own_process("a_probed_camera_listed_again_under_another_number_gets_one_leg") {
        return;
    }
    let fixture = Fixture::new();
    let engine = two_cameras(&fixture, "rear", 90, false);
    *engine.device_registry_guard() =
        registry_with_devices(vec![unit("front", "usb:5-1"), unit("rear", "usb:6-1")]);
    CAMERA.lock().as_mut().unwrap().returns_as = Some(unit("a-lower-number", "usb:6-1"));
    let legs = Arc::new(parking_lot::Mutex::new(Vec::new()));
    engine.set_test_leg_realizer(Arc::new({
        let legs = Arc::clone(&legs);
        move |pipeline, switch, id, index| {
            legs.lock().push(id.to_string());
            realize_fake_playable(pipeline, switch, id, index).map(Some)
        }
    }));
    engine
        .start(start_params(Some("rear")))
        .await
        .expect("the Start re-encodes");
    let encode = started(&engine);
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(encode.route_reason.as_deref(), Some("gop-too-long"));
    assert_eq!(*legs.lock(), ["front", "rear"]);
    assert_eq!(encode.active_input.as_deref(), Some("rear"));
}

/// The rear camera of two, or the only one, passing through.
async fn passing_through(fixture: &Fixture, alone: bool) -> Arc<Engine> {
    let engine = two_cameras(fixture, "rear", 10, true);
    let mut rear = unit("rear", "usb:6-1");
    rear.serial = Some("rear".into());
    let mut cameras = vec![rear];
    if !alone {
        cameras.push(unit("front", "usb:5-1"));
    }
    *engine.device_registry_guard() = registry_with_devices(cameras);
    // A re-encoding leg opens its camera through libuvc too.
    engine.set_test_leg_realizer(Arc::new({
        let registry = engine.device_registry();
        move |pipeline, switch, id, index| {
            {
                let mut registry = registry.lock().unwrap();
                let now = Instant::now();
                registry.observe_removed(id, now);
                registry.flush(now);
            }
            realize_fake_playable(pipeline, switch, id, index).map(Some)
        }
    }));
    engine
        .start(start_params(Some("rear")))
        .await
        .expect("the Start passes through");
    assert_eq!(started(&engine).passthrough, Some(true));
    Arc::new(engine)
}

/// The cable is pulled: the source posts its error, as libuvc's read does.
fn unplug(engine: &Engine) {
    CAMERA.lock().as_mut().unwrap().gone = true;
    let source = {
        let inner = engine.inner.lock();
        let pipeline = &inner.session.as_ref().unwrap().pipeline;
        pipeline
            .children()
            .into_iter()
            .find(|element| element.name().starts_with("passthrough:rear:"))
            .expect("the source names its camera")
    };
    let router = CaptureErrorRouter::live(Arc::clone(&engine.inner));
    assert!(router
        .route(Some(source.upcast_ref()), "unplugged")
        .is_none());
}

/// The cable is back and discovery lists the camera, on a port and number of its own.
fn replug(engine: &Engine, id: &str, port: &str) {
    CAMERA.lock().as_mut().unwrap().gone = false;
    let mut camera = unit(id, port);
    camera.serial = Some("rear".into());
    {
        let mut registry = engine.device_registry_guard();
        let now = Instant::now();
        registry.observe_video(camera, now);
        registry.flush(now);
    }
    engine.capture_rebind_tick();
}

/// Run the one transition that is queued, to its end.
async fn transition(engine: &Arc<Engine>) {
    let (ended, end) = tokio::sync::oneshot::channel();
    let (resume, held) = std::sync::mpsc::channel();
    *engine.recovery_clear_barrier.lock() = Some((ended, held));
    assert!(
        engine.internal_transition_tick(&tokio::runtime::Handle::current()),
        "a transition is queued"
    );
    tokio::time::timeout(GOP_PROBE_MAX * 4, end)
        .await
        .expect("the transition ends")
        .unwrap();
    resume.send(()).unwrap();
}

/// The camera has been back for the dwell that a resume asks for.
fn after_the_dwell() -> Instant {
    Instant::now() + Duration::from_millis(RESUME_STABLE_DWELL_MS)
}

fn waiting_for(engine: &Engine) -> Vec<String> {
    let inner = engine.inner.lock();
    inner.session.as_ref().unwrap().cameras.lost()
}

/// Every other camera loss is followed by a rejoin. The stream that stands in for
/// passthrough was built without the lost camera, so nothing waited for this one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replugged_camera_returns_to_the_stream_and_passes_through_again() {
    if !in_own_process("a_replugged_camera_returns_to_the_stream_and_passes_through_again") {
        return;
    }
    for (alone, id, port) in [
        (true, "rear", "usb:6-1"),
        (false, "rear", "usb:6-1"),
        (true, "another-number", "usb:6-1"),
        (true, "another-number", "usb:7-1"),
    ] {
        let case = format!("alone={alone}, back as {id} on {port}");
        let fixture = Fixture::new();
        let engine = passing_through(&fixture, alone).await;
        unplug(&engine);
        transition(&engine).await;
        let stand_in = started(&engine);
        assert_eq!(stand_in.passthrough, Some(false), "{case}");
        assert_eq!(
            stand_in.active_input.as_deref(),
            Some(if alone { STANDBY_LEG_ID } else { "front" }),
            "{case}"
        );
        assert_eq!(waiting_for(&engine), ["rear"], "{case}");

        replug(&engine, id, port);
        assert!(waiting_for(&engine).is_empty(), "{case}");
        if alone {
            let back = started(&engine);
            assert_eq!(back.active_input.as_deref(), Some(id), "{case}");
        }
        // An Apply can rebuild the stand-in before the dwell is over.
        engine.passthrough_suspend_tick();
        {
            let inner = engine.inner.lock();
            let camera = inner.suspended_pick().unwrap().camera().unwrap();
            assert_eq!(
                (
                    inner.cameras().picked_name(),
                    camera.physical_group_id.as_deref()
                ),
                (Some("rear"), Some(port)),
                "{case}"
            );
        }

        engine.passthrough_suspend_tick_at(after_the_dwell());
        transition(&engine).await;
        let resumed = started(&engine);
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(
            (resumed.passthrough, resumed.active_input.as_deref()),
            (Some(true), Some("rear")),
            "{case}: {resumed:?}"
        );
    }
}

/// A camera lost again while passthrough resumes leaves the safe harbor, which has
/// no camera at all, to build the next stand-in from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_lost_during_its_resume_is_still_waited_for() {
    if !in_own_process("a_camera_lost_during_its_resume_is_still_waited_for") {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through(&fixture, true).await;
    unplug(&engine);
    transition(&engine).await;
    replug(&engine, "rear", "usb:6-1");
    engine.passthrough_suspend_tick_at(after_the_dwell());
    CAMERA.lock().as_mut().unwrap().gone = true;
    transition(&engine).await;
    assert!(
        waiting_for(&engine).is_empty(),
        "the safe harbor has no camera"
    );

    engine.passthrough_suspend_tick();
    transition(&engine).await;
    assert_eq!(waiting_for(&engine), ["rear"]);
    replug(&engine, "rear", "usb:6-1");
    assert_eq!(started(&engine).active_input.as_deref(), Some("rear"));
    engine.passthrough_suspend_tick_at(after_the_dwell());
    transition(&engine).await;
    let resumed = started(&engine);
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(resumed.passthrough, Some(true), "{resumed:?}");
}
