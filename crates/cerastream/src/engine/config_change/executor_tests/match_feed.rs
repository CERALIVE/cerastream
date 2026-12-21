use super::*;
use cerastream_ipc::messages::PictureShape;
use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};
use std::sync::atomic::{AtomicBool, Ordering};

static NO_SIGNAL: AtomicBool = AtomicBool::new(false);
static READS: Mutex<Vec<String>> = Mutex::new(Vec::new());

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Camera(Mutex<String>);
    #[glib::object_subclass]
    impl ObjectSubclass for Camera {
        const NAME: &'static str = "CerastreamReturnedCamera";
        type Type = super::Camera;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Camera {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                std::sync::OnceLock::new();
            PROPERTIES.get_or_init(|| vec![glib::ParamSpecString::builder("device").build()])
        }
        fn set_property(&self, _: usize, value: &glib::Value, _: &glib::ParamSpec) {
            *self.0.lock() = value.get().unwrap();
        }
        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            self.0.lock().to_value()
        }
        fn constructed(&self) {
            self.parent_constructed();
            // Let the camera open normally in both cases. With no signal it
            // reaches EOS without producing a single JPEG.
            let count = if NO_SIGNAL.load(Ordering::SeqCst) {
                0
            } else {
                2
            };
            let source = gst::parse::bin_from_description(
                &format!(
                    "videotestsrc num-buffers={count} ! video/x-raw,width=640,height=480 ! jpegenc"
                ),
                true,
            )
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
                    &gst::Caps::builder("image/jpeg").build(),
                )
                .unwrap()]
            })
        }
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToPaused {
                READS.lock().push(self.0.lock().clone());
            }
            self.parent_change_state(step)
        }
    }
    impl BinImpl for Camera {}
}
glib::wrapper! {
    pub struct Camera(ObjectSubclass<imp::Camera>) @extends gst::Bin, gst::Element, gst::Object;
}

#[tokio::test]
async fn returned_mjpeg_is_measured_once_or_rolls_back_exactly() {
    const CHILD: &str = "CERASTREAM_RETURNED_CAMERA";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    gst::init().unwrap();
    if let Some(old) = gst::ElementFactory::find("v4l2src") {
        gst::Registry::get().remove_feature(&old);
    }
    gst::Element::register(None, "v4l2src", gst::Rank::NONE, Camera::static_type()).unwrap();
    for missing in [false, true] {
        NO_SIGNAL.store(missing, Ordering::SeqCst);
        READS.lock().clear();
        let node = "/dev/video7".to_string();
        let (engine, _) = fixture("/dev/video1", BarrierOutcome::Resolved { node });
        let mut previous = current_params();
        previous.picture_shape = Some(PictureShape::MatchFeed);
        previous.locked_size = Some("1080x1440".into());
        engine
            .inner
            .lock()
            .intent
            .on_operator_start(previous.clone());
        engine.force_known_good(previous);
        let opened = rebuilds(&engine, vec![camera("camera-A", "/dev/video1")], "");
        let mut intended = request();
        intended.picture_shape = Some(PictureShape::MatchFeed);
        let result = engine
            .run_change(
                "match",
                PreparedChange {
                    projection: intended.clone(),
                    intended,
                    claimed: None,
                },
                ChangeDeadlines::PRODUCTION,
            )
            .await;
        assert_eq!(*READS.lock(), ["/dev/video7"]);
        let (phase, size, source, reason) = if missing {
            (
                ConfigChangePhase::Reverted,
                "1080x1440",
                "libuvch264",
                Some("no-picture-to-match"),
            )
        } else {
            (ConfigChangePhase::Applied, "1440x1080", "usb_mjpeg", None)
        };
        assert_eq!(result.phase, phase, "{result:?}");
        assert_eq!(result.reason.as_deref(), reason);
        assert_eq!(result.locked_size.as_deref(), Some(size));
        assert_eq!(
            engine
                .known_good_confirmed()
                .unwrap()
                .locked_size
                .as_deref(),
            Some(size)
        );
        assert_eq!(*opened.lock(), [(source.to_string(), "/dev/video7".into())]);
    }
}
