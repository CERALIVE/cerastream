//! What a stream reports as captured from an HDMI input. The signal has one size, whatever
//! the output is.

use super::*;
use crate::engine::mic_routes::tests::Fixture;
use gstreamer::{glib, subclass::prelude::*};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Hdmi;
    #[glib::object_subclass]
    impl ObjectSubclass for Hdmi {
        const NAME: &'static str = "CerastreamHdmiSignal";
        type Type = super::Hdmi;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Hdmi {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
            PROPS.get_or_init(|| vec![glib::ParamSpecString::builder("device").build()])
        }
        fn set_property(&self, _: usize, _: &glib::Value, _: &glib::ParamSpec) {}
        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            None::<String>.to_value()
        }
        fn constructed(&self) {
            self.parent_constructed();
            let signal = gst::parse::bin_from_description(
                "videotestsrc is-live=true \
                 ! capsfilter caps=video/x-raw,format=I420,width=1920,height=1080,framerate=60/1",
                true,
            )
            .unwrap();
            let bin = self.obj();
            bin.add(&signal).unwrap();
            let pad = gst::GhostPad::from_template_with_target(
                &bin.pad_template("src").unwrap(),
                &signal.static_pad("src").unwrap(),
            )
            .unwrap();
            bin.add_pad(&pad).unwrap();
        }
    }
    impl GstObjectImpl for Hdmi {}
    impl ElementImpl for Hdmi {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static T: std::sync::OnceLock<Vec<gst::PadTemplate>> = std::sync::OnceLock::new();
            T.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &gst::Caps::builder("video/x-raw").build(),
                )
                .unwrap()]
            })
        }
    }
    impl BinImpl for Hdmi {}
}
glib::wrapper! {
    pub struct Hdmi(ObjectSubclass<imp::Hdmi>) @extends gst::Bin, gst::Element, gst::Object;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_hdmi_input_reports_its_signal_whatever_the_output_is() {
    const CHILD: &str = "CERASTREAM_HDMI_SIGNAL";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    gst::init().unwrap();
    gst::Element::register(None, "v4l2src", gst::Rank::PRIMARY, Hdmi::static_type()).unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let signal = CapsEntry::new("video/x-raw")
        .dims(1920, 1080)
        .framerate("60/1");
    let device = DiscoveredDevice::video("HDMI", "front").with_caps_entries(vec![signal]);
    *engine.device_registry_guard() = registry_with(device);

    for (shape, resolution, framerate, output) in [
        ("widescreen", "1920x1080", 60., "1920x1080"),
        ("widescreen", "1280x720", 30., "1280x720"),
        ("vertical", "852x480", 60., "480x852"),
    ] {
        let mut params = race_start_params();
        params.pipeline = "hdmi".into();
        params.input_id = Some("front".into());
        params.picture_shape = Some(serde_json::from_value(serde_json::json!(shape)).unwrap());
        params.resolution = Some(resolution.into());
        params.framerate = Some(framerate);
        engine.start(params).await.unwrap();
        let active = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                {
                    let inner = engine.inner.lock();
                    let session = inner.session.as_ref().unwrap();
                    let leg = session.legs.iter().find(|leg| leg.id == "front").unwrap();
                    if crate::engine::session_switch::negotiated_capture_mode(leg).is_some() {
                        break session.active_encode();
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the signal is captured");
        engine.stop(None).await.unwrap();

        assert_eq!(
            (active.resolution.as_str(), active.framerate),
            (output, framerate)
        );
        let captured = active.capture.unwrap().active_source.unwrap();
        assert_eq!(captured.input_id, "front");
        assert_eq!(
            (captured.width, captured.height, captured.framerate),
            (1920, 1080, 60.),
            "{output}"
        );
        // These say that the input falls short of what was asked, and this one never does.
        assert!(!captured.retimed && !captured.rescaled, "{output}");
    }
}
