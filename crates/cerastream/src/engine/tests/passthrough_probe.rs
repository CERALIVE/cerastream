//! A Start asked to pass a camera through opens it twice: the GOP probe measures
//! its keyframe interval, then the stream uses it. No test ran that probe, so
//! nothing showed that it never found its own sink and answered "unknown" for
//! every camera. Nor that its open takes the camera out of discovery: libuvc
//! detaches `uvcvideo`, the v4l2 node goes and the row with it, and neither is
//! back by the time the rest of the Start looks the camera up.

use super::passthrough_start::uvc_start;
use super::*;
use gstreamer::glib;
use gstreamer::subclass::prelude::*;

use crate::engine::capture_resilience_tests::realize_fake_playable;
use crate::engine::mic_routes::{tests::Fixture, CaptureRelease};
use crate::engine::probe::probe_gop;

/// What the next `libuvch264src` delivers, always 640x360 at 30 fps.
struct Stand {
    encoder: &'static str,
    keyframe_every: u32,
    live: bool,
    /// The discovery row its open removes.
    row: Option<(Arc<std::sync::Mutex<DeviceRegistry>>, String)>,
}

static CAMERA: parking_lot::Mutex<Option<Stand>> = parking_lot::Mutex::new(None);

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
        fn constructed(&self) {
            self.parent_constructed();
            let stand = CAMERA.lock();
            let stand = stand.as_ref().expect("a camera is set up");
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", stand.live)
                .build()
                .unwrap();
            let raw = gst::ElementFactory::make("capsfilter")
                .property_from_str(
                    "caps",
                    "video/x-raw,format=I420,width=640,height=360,framerate=30/1",
                )
                .build()
                .unwrap();
            let encoder = gst::ElementFactory::make(stand.encoder)
                .property_from_str("tune", "zerolatency")
                .property_from_str("speed-preset", "ultrafast")
                .property_from_str("key-int-max", &stand.keyframe_every.to_string())
                .property_from_str("option-string", "scenecut=0")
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
            if step == gst::StateChange::ReadyToPaused {
                if let Some((registry, id)) = &CAMERA.lock().as_ref().unwrap().row {
                    let mut registry = registry.lock().unwrap();
                    let now = Instant::now();
                    registry.observe_removed(id, now);
                    registry.flush(now);
                }
            }
            self.parent_change_state(step)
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
                    encoder,
                    keyframe_every,
                    live: false,
                    row: None,
                });
                let probe = probe_gop(&kind, owner).expect("the probe runs");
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
        encoder: "x264enc",
        keyframe_every,
        live,
        row: Some((engine.device_registry(), opened.into())),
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

fn start_params(picked: Option<&str>) -> StartParams {
    let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
    params.input_id = picked.map(str::to_owned);
    params
}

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
