use super::*;
use crate::engine::mic_routes::tests::Fixture;
use cerastream_core::preview::{
    leg_control::PreviewCapture, PreviewActivation, PreviewSourceFailure,
};
use gstreamer::{glib, subclass::prelude::*};

static OPENS: AtomicUsize = AtomicUsize::new(0);
pub(super) static PROGRAM_OPEN: parking_lot::Mutex<Option<fn() -> std::fs::File>> =
    parking_lot::Mutex::new(None);
/// Runs just before the program, not its probe, opens this node.
type NodeChange = (&'static str, fn());
pub(super) static AT_PROGRAM_OPEN: parking_lot::Mutex<Option<NodeChange>> =
    parking_lot::Mutex::new(None);
static NODE_OPENS: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
/// Send raw pictures, as a USB capture stick does.
pub(super) static RAW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RECORDING: std::sync::OnceLock<super::recorded_camera::Recording> =
    std::sync::OnceLock::new();
static REQUESTS: parking_lot::Mutex<Vec<(u32, u32, f64)>> = parking_lot::Mutex::new(Vec::new());

#[path = "orientation_strict.rs"]
mod strict;

mod camera {
    use super::*;
    #[derive(Default)]
    pub struct Camera {
        native: parking_lot::Mutex<Option<String>>,
        device: parking_lot::Mutex<Option<String>>,
        opened: parking_lot::Mutex<Option<std::fs::File>>,
    }
    #[glib::object_subclass]
    impl ObjectSubclass for Camera {
        const NAME: &'static str = "CerastreamOrientationMjpegSource";
        type Type = super::Mjpeg;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Camera {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
            PROPS.get_or_init(|| {
                vec![
                    glib::ParamSpecString::builder("device").build(),
                    glib::ParamSpecInt::builder("device-fd").read_only().build(),
                ]
            })
        }
        fn set_property(&self, _: usize, value: &glib::Value, _: &glib::ParamSpec) {
            let id = value.get::<Option<String>>().unwrap();
            if let Some(modes) = strict::MODES.get() {
                let id = id.as_deref().unwrap();
                *self.native.lock() = Some(strict::native(id));
                if let Some(marks) = strict::camera_pictures::of(id, modes) {
                    if strict::camera_pictures::tagged() && strict::rate_of(id) == 60 {
                        self.obj()
                            .by_name("camera-clock")
                            .unwrap()
                            .set_property_from_str(
                                "caps",
                                "video/x-raw,format=I420,width=16,height=16,framerate=60/1",
                            );
                    }
                    super::super::recorded_camera::send(self.obj().upcast_ref(), marks);
                }
            }
            *self.device.lock() = id;
        }
        fn property(&self, _: usize, spec: &glib::ParamSpec) -> glib::Value {
            if spec.name() == "device-fd" {
                use std::os::fd::AsRawFd;
                return self
                    .opened
                    .lock()
                    .as_ref()
                    .map_or(-1, AsRawFd::as_raw_fd)
                    .to_value();
            }
            if spec.name() == "device" && strict::camera_pictures::tagged() {
                return self.device.lock().clone().to_value();
            }
            None::<String>.to_value()
        }
        fn constructed(&self) {
            self.parent_constructed();
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            let bin = self.obj();
            if RAW.load(Ordering::SeqCst) {
                bin.add(&source).unwrap();
                let pad = gst::GhostPad::from_template_with_target(
                    &bin.pad_template("src").unwrap(),
                    &source.static_pad("src").unwrap(),
                )
                .unwrap();
                bin.add_pad(&pad).unwrap();
                return;
            }
            let recordings = RECORDING
                .get()
                .map(|one| vec![one.clone()])
                .or_else(|| strict::MODES.get().cloned());
            let jpeg = if let Some(recordings) = recordings {
                let jpeg = super::super::recorded_camera::replaying(recordings, false);
                let tick = gst::ElementFactory::make("capsfilter")
                    .name("camera-clock")
                    .property_from_str("caps", super::super::recorded_camera::TICK)
                    .build()
                    .unwrap();
                bin.add_many([&source, &tick, &jpeg]).unwrap();
                gst::Element::link_many([&source, &tick, &jpeg]).unwrap();
                jpeg
            } else {
                let jpeg = gst::ElementFactory::make("jpegenc").build().unwrap();
                bin.add_many([&source, &jpeg]).unwrap();
                source.link(&jpeg).unwrap();
                jpeg
            };
            let jpeg = if strict::MODES.get().is_some() {
                let filter = gst::ElementFactory::make("capsfilter")
                    .name("native")
                    .build()
                    .unwrap();
                bin.add(&filter).unwrap();
                jpeg.link(&filter).unwrap();
                filter
            } else {
                jpeg
            };
            let pad = gst::GhostPad::from_template_with_target(
                &bin.pad_template("src").unwrap(),
                &jpeg.static_pad("src").unwrap(),
            )
            .unwrap();
            bin.add_pad(&pad).unwrap();
        }
    }
    impl GstObjectImpl for Camera {}
    impl ElementImpl for Camera {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static T: std::sync::OnceLock<Vec<gst::PadTemplate>> = std::sync::OnceLock::new();
            T.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &"image/jpeg; video/x-raw".parse::<gst::Caps>().unwrap(),
                )
                .unwrap()]
            })
        }
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::NullToReady && strict::MODES.get().is_some() {
                let id = self.device.lock().clone();
                if let Some(id) = id {
                    if !strict::opens(&id) {
                        gst::element_imp_error!(
                            self,
                            gst::ResourceError::NotFound,
                            ["{id} is gone"]
                        );
                        return Err(gst::StateChangeError);
                    }
                    strict::can_fall_silent(self.obj().upcast_ref(), &id);
                }
            }
            if step == gst::StateChange::NullToReady && OPENS.load(Ordering::SeqCst) == 1 {
                let hook = PROGRAM_OPEN.lock().take();
                if let Some(open) = hook {
                    *self.opened.lock() = Some(open());
                }
            }
            if step == gst::StateChange::NullToReady && self.opened.lock().is_none() {
                self.open_node()?;
            }
            if step == gst::StateChange::ReadyToPaused {
                // Like the device, reject an unsupported tuple on activation,
                // not while the graph is still linking the source pad.
                if let Some(caps) = self.native.lock().as_deref() {
                    self.obj()
                        .by_name("native")
                        .unwrap()
                        .set_property_from_str("caps", caps);
                }
                OPENS.fetch_add(1, Ordering::SeqCst);
                if RAW.load(Ordering::SeqCst) {
                    return self.parent_change_state(step);
                }
                let caps = self
                    .obj()
                    .static_pad("src")
                    .unwrap()
                    .peer()
                    .unwrap()
                    .parent_element()
                    .unwrap()
                    .property::<gst::Caps>("caps");
                if let Some(mode) = crate::engine::probe::caps_mode(&caps) {
                    REQUESTS.lock().push(mode);
                }
            }
            self.parent_change_state(step)
        }
    }
    impl BinImpl for Camera {}
    impl Camera {
        /// Like `v4l2src`: whichever camera has the node now, or an error.
        fn open_node(&self) -> Result<(), gst::StateChangeError> {
            let Some(device) = self.device.lock().clone() else {
                return Ok(());
            };
            let Some(node) = super::super::camera_identity::device_file(&device) else {
                return Ok(());
            };
            let again = {
                let mut opens = NODE_OPENS.lock();
                let again = opens.contains(&device);
                opens.push(device.clone());
                again
            };
            let change = again
                .then(|| AT_PROGRAM_OPEN.lock().take_if(|(at, _)| *at == device))
                .flatten();
            if let Some((_, change)) = change {
                change();
            }
            let opened = std::fs::File::open(node).map_err(|error| {
                gst::element_imp_error!(self, gst::ResourceError::NotFound, ["{device}: {error}"]);
                gst::StateChangeError
            })?;
            *self.opened.lock() = Some(opened);
            Ok(())
        }
    }
}
glib::wrapper! {
    pub struct Mjpeg(ObjectSubclass<camera::Camera>) @extends gst::Bin,gst::Element,gst::Object;
}

pub(super) fn isolated() -> bool {
    const CHILD: &str = "CERASTREAM_ORIENT_JPEG";
    if std::env::var_os(CHILD).is_some() {
        gst::init().unwrap();
        gst::Element::register(None, "v4l2src", gst::Rank::PRIMARY, Mjpeg::static_type()).unwrap();
        return true;
    }
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    for line in String::from_utf8_lossy(&result.stdout).lines() {
        let shown = [
            "Inset release to Applied:",
            "Inset motion:",
            "Black pictures:",
        ];
        if shown.iter().any(|own| line.starts_with(own)) {
            println!("{line}");
        }
    }
    assert!(
        result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    for line in String::from_utf8_lossy(&result.stdout).lines() {
        if line.starts_with("Camera sequences part ") {
            println!("{line}");
        }
    }
    false
}

fn camera(serial: &str, portrait: bool) -> DiscoveredDevice {
    let mut rows = vec![
        CapsEntry::new("video/x-h264")
            .dims(640, 360)
            .framerate("30/1"),
        CapsEntry::new("image/jpeg")
            .dims(320, 240)
            .framerate("30/1"),
    ];
    if portrait {
        rows.push(
            CapsEntry::new("image/jpeg")
                .dims(240, 320)
                .framerate("30/1")
                .framerate("25/1"),
        );
    }
    let mut device = DiscoveredDevice::video("test", "front").with_caps_entries(rows);
    device.serial = Some(serial.into());
    device
}

#[test]
fn orientation_idle_redial_revalidates_the_complete_tuple_before_reuse() {
    if !isolated() {
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let replace =
        |id, portrait| *engine.device_registry_guard() = registry_with(camera(id, portrait));
    replace("one", true);
    let (tx, _rx) = tokio::sync::broadcast::channel(32);
    engine.set_preview_publisher(tx);
    let leg = engine.preview_leg_control();
    let dial = |orientation: &str, fps, activate| {
        leg.open_preview(
            Some("front"),
            PreviewCapture {
                source_orientation: Some(orientation.into()),
                input_mode: Some("mjpeg".into()),
                resolution: Some("1920x1080".into()),
                framerate: Some(fps),
            },
            activate,
        )
    };
    assert_eq!(dial("portrait", 60., true), Some(PreviewActivation::Active));
    assert_eq!(dial("portrait", 30., false), None);
    assert_eq!(OPENS.load(Ordering::SeqCst), 1);
    assert_eq!(
        dial("portrait", 25., false),
        Some(PreviewActivation::Active)
    );
    assert_eq!(
        dial("landscape", 30., false),
        Some(PreviewActivation::Active)
    );
    assert_eq!(OPENS.load(Ordering::SeqCst), 3);
    replace("two", true);
    assert_eq!(
        dial("portrait", 30., false),
        Some(PreviewActivation::Failed(
            PreviewSourceFailure::SourceUnavailable
        ))
    );
    assert_eq!(OPENS.load(Ordering::SeqCst), 3);
    assert_eq!(dial("portrait", 30., true), Some(PreviewActivation::Active));
    replace("two", false);
    assert_eq!(
        dial("portrait", 30., false),
        Some(PreviewActivation::Failed(
            PreviewSourceFailure::SourceOrientationUnavailable
        ))
    );
    assert_eq!(OPENS.load(Ordering::SeqCst), 4);
    assert_eq!(
        REQUESTS.lock().as_slice(),
        &[
            (240, 320, 30.),
            (240, 320, 25.),
            (320, 240, 30.),
            (240, 320, 30.)
        ]
    );
    leg.deactivate();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_websocket_redial_only_reuses_the_same_open_mode() {
    use cerastream_core::preview::{teardown::PreviewTimings, PreviewServer};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    if !isolated() {
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    *engine.device_registry_guard() = registry_with(camera("one", true));
    let server = Arc::new(
        PreviewServer::from_leg(engine.preview_leg_control()).with_timings(PreviewTimings {
            teardown_debounce: Duration::from_secs(30),
            ..Default::default()
        }),
    );
    engine.set_preview_publisher(server.publisher());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(server.serve(listener));
    let exercise = async {
        for (dir, fps, opens) in [
            ("portrait", 60, 1),
            ("portrait", 30, 1),
            ("landscape", 30, 2),
        ] {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
                .await
                .unwrap();
            let start = serde_json::json!({"action":"start","tier":"webcodecs","input_id":"front","input_mode":"mjpeg","source_orientation":dir,"resolution":"1920x1080","framerate":fps});
            ws.send(Message::text(start.to_string())).await.unwrap();
            let mut configured = false;
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Text(text) => {
                        let config: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(config["tier"], "webcodecs", "{config}");
                        configured = true;
                    }
                    Message::Binary(bytes) if configured && !bytes.is_empty() => break,
                    _ => {}
                }
            }
            assert_eq!(OPENS.load(Ordering::SeqCst), opens);
            ws.close(None).await.unwrap();
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(20), exercise).await;
    task.abort();
    engine.preview_leg_control().deactivate();
    result.unwrap();
    assert_eq!(
        REQUESTS.lock().as_slice(),
        &[(240, 320, 30.), (320, 240, 30.)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_pocket_portrait_at_2160p30_reaches_idle_probe_and_active_source() {
    if !isolated() {
        return;
    }
    RECORDING
        .set(super::recorded_camera::record(
            "video/x-raw,format=I420,width=1080,height=1920,framerate=30/1 ! jpegenc",
            1,
        ))
        .unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let device = DiscoveredDevice::video("Pocket 3", "front").with_caps_entries(vec![
        CapsEntry::new("image/jpeg")
            .dims(3840, 2160)
            .framerate("30/1"),
        CapsEntry::new("image/jpeg")
            .dims(1080, 1920)
            .framerate("30/1"),
    ]);
    *engine.device_registry_guard() = registry_with(device);
    let (tx, _rx) = tokio::sync::broadcast::channel(32);
    engine.set_preview_publisher(tx);
    let leg = engine.preview_leg_control();
    let frame = PreviewCapture {
        source_orientation: Some("portrait".into()),
        input_mode: Some("mjpeg".into()),
        resolution: Some("3840x2160".into()),
        framerate: Some(30.),
    };
    assert_eq!(
        leg.open_preview(Some("front"), frame, true),
        Some(PreviewActivation::Active)
    );
    leg.deactivate();
    let mut params = race_start_params();
    params.pipeline = "auto".into();
    params.input_id = Some("front".into());
    params.input_mode = Some(CaptureDeviceKind::Mjpeg);
    params.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Portrait);
    params.resolution = Some("3840x2160".into());
    params.framerate = Some(30.);
    params.picture_shape = Some(cerastream_ipc::messages::PictureShape::Vertical);
    params.locked_size = Some("480x852".into());
    let result = engine.start(params).await.unwrap();
    let active = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .active_encode();
    engine.stop(None).await.unwrap();
    assert_eq!(result.locked_size.as_deref(), Some("480x852"));
    let mode = active.capture.unwrap().active_source.unwrap();
    assert_eq!((mode.width, mode.height, mode.framerate), (1080, 1920, 30.));
    assert_eq!(
        REQUESTS.lock().as_slice(),
        &[(1080, 1920, 30.); 3],
        "idle, readiness, live"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_same_codec_changed_rate_measures_only_after_release() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(camera("one", true));
    let mut params = race_start_params();
    params.pipeline = "auto".into();
    params.input_id = Some("front".into());
    params.input_mode = Some(CaptureDeviceKind::Mjpeg);
    params.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Portrait);
    params.resolution = Some("852x480".into());
    params.framerate = Some(30.);
    engine.start(params).await.unwrap();
    let before = REQUESTS.lock().len();
    let result = engine
        .change_config(
            serde_json::from_value(
                serde_json::json!({"picture_shape":"match-feed","framerate":25}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(
        result.phase,
        cerastream_ipc::messages::ConfigChangePhase::Applied,
        "{result:?}"
    );
    assert_eq!(result.locked_size.as_deref(), Some("480x640"));
    assert_eq!(
        &REQUESTS.lock()[before..],
        &[(240, 320, 25.); 3],
        "measurement, readiness, live"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_active_source_is_the_opened_camera_not_the_program() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(camera("one", true));
    let mut params = race_start_params();
    params.pipeline = "auto".into();
    params.input_id = Some("front".into());
    params.input_mode = Some(CaptureDeviceKind::Mjpeg);
    params.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Portrait);
    params.resolution = Some("852x480".into());
    params.framerate = Some(60.);
    params.video_passthrough = Some(VideoPassthrough::On);
    engine.start(params).await.unwrap();
    let active = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .active_encode();
    engine.stop(None).await.unwrap();
    let mode = active.capture.unwrap().active_source.unwrap();
    assert_eq!((mode.width, mode.height, mode.framerate), (240, 320, 30.));
    assert!(mode.retimed && mode.rescaled);
    assert_eq!(
        (active.resolution.as_str(), active.framerate),
        ("852x480", 60.)
    );
    assert_eq!(active.route_reason.as_deref(), Some("caps-change"));
}
