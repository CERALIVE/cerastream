use super::*;
use crate::engine::{capture::hdmirx, composition, converter_preflight};
use gst::glib;

mod imp {
    use super::*;
    use gst::subclass::prelude::*;
    use std::sync::OnceLock;

    #[derive(Default)]
    pub struct Converter(std::sync::Mutex<bool>);

    #[glib::object_subclass]
    impl ObjectSubclass for Converter {
        const NAME: &'static str = "CeraFitConverter";
        type Type = super::Converter;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for Converter {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPS.get_or_init(|| vec![glib::ParamSpecBoolean::builder("fit").build()])
        }

        fn set_property(&self, _: usize, value: &glib::Value, _: &glib::ParamSpec) {
            *self.0.lock().unwrap() = value.get().unwrap();
        }

        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            self.0.lock().unwrap().to_value()
        }
    }

    impl GstObjectImpl for Converter {}
    impl ElementImpl for Converter {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
            Some(META.get_or_init(|| {
                gst::subclass::ElementMetadata::new(
                    "Fit fixture",
                    "Generic",
                    "Converter property trial",
                    "CeraLive",
                )
            }))
        }
    }
}

glib::wrapper! {
    pub struct Converter(ObjectSubclass<imp::Converter>) @extends gst::Element, gst::Object;
}

#[test]
fn old_and_new_converter_keep_their_complete_graph_contracts() {
    const CASE: &str = "CERASTREAM_FIT_TRIAL";
    let Ok(case) = std::env::var(CASE) else {
        for case in ["legacy", "fit"] {
            use std::os::unix::fs::MetadataExt;
            let journal = tempfile::NamedTempFile::new().unwrap();
            let meta = journal.as_file().metadata().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CASE, case)
                .env("JOURNAL_STREAM", format!("{}:{}", meta.dev(), meta.ino()))
                .stderr(journal.reopen().unwrap())
                .output()
                .unwrap();
            let records = std::fs::read_to_string(journal.path()).unwrap();
            assert!(result.status.success(), "{case}: {records}");
            assert_eq!(records.lines().count(), usize::from(case == "legacy"));
            assert!(!records.starts_with("<3>") && !records.starts_with("<4>"));
        }
        return;
    };
    gst::init().unwrap();
    let fit = case == "fit";
    let (class, par, converter) = if fit {
        (
            Converter::static_type(),
            ",pixel-aspect-ratio=1/1",
            ElementSpec::new("rgaconvert").prop("fit", "true"),
        )
    } else {
        (
            gst::ElementFactory::make("identity")
                .build()
                .unwrap()
                .type_(),
            "",
            ElementSpec::new("rgaconvert"),
        )
    };
    gst::Element::register(None, "rgaconvert", gst::Rank::NONE, class).unwrap();
    let plan = PlatformPlan::new(HardwareKind::Rk3588);
    let template = graph::build(
        graph::PlatformProfile::Rk3588,
        graph::SourceKind::TestPattern,
        graph::EncodeSpec::new(graph::VideoCodec::H264, graph::AudioCodec::Aac),
        &output(),
    )
    .unwrap();
    let index = template
        .elements
        .iter()
        .position(|e| e.factory == "rgaconvert")
        .unwrap();
    assert_eq!(template.elements[index], converter);
    assert_eq!(
        template.elements[index + 1],
        ElementSpec::caps(&format!("video/x-raw(memory:DMABuf),format=NV12{par}"))
    );
    let caps = leg_output_caps(&output(), plan.kind);
    assert_eq!(
        caps,
        format!("video/x-raw,format=NV12{par},width=1920,height=1080,framerate=30/1")
    );
    let capture =
        |caps: &str| build_capture_leg_spec_with_probes(&camera(), caps, plan, true, &[]).unwrap();
    let leg = capture(&caps);
    if !fit {
        assert_eq!(
            graph::render_launch_string(&leg),
            include_str!("../../../tests/fixtures/assembly-freeze/Rk3588-capture-camlink.pipeline")
        );
    }
    let element = make_from_spec(&leg.elements[1]).unwrap();
    graph::apply_properties(&element, &leg.elements[1]).unwrap();
    assert_eq!(
        element
            .find_property("fit")
            .map(|_| element.property::<bool>("fit")),
        fit.then_some(true)
    );
    assert_eq!(
        network_video_branch_plan(&caps, plan),
        [
            converter.clone(),
            ElementSpec::new("videorate")
                .prop("skip-to-first", "true")
                .prop("max-duplication-time", "1500000000"),
            ElementSpec::caps(&caps),
            ElementSpec::new("queue"),
        ]
    );
    assert_eq!(
        synthetic_leg_plan(&caps, "black", plan),
        [
            ElementSpec::new("videotestsrc")
                .prop("is-live", "true")
                .prop("pattern", "black"),
            converter.clone(),
            ElementSpec::new("videorate"),
            ElementSpec::caps(&caps),
            ElementSpec::new("queue"),
        ]
    );
    for (format, expected) in [
        (composition::COMPOSITOR_PIXEL_FORMAT, "NV12"),
        (composition::SECONDARY_PIXEL_FORMAT, "BGRA"),
    ] {
        let target = composition::composition_caps(&output(), format);
        assert_eq!(target, format!("video/x-raw(memory:DMABuf),format={expected}{par},width=1920,height=1080,framerate=30/1,interlace-mode=progressive"));
        assert_eq!(
            capture(&target).elements,
            [
                ElementSpec::new("v4l2src")
                    .with_role(Role::VideoSource)
                    .prop("device", "/dev/video1")
                    .prop("io-mode", "dmabuf"),
                converter.clone(),
                ElementSpec::new("videorate"),
                ElementSpec::caps(&target),
                ElementSpec::new("queue"),
            ]
        );
    }
    for width in [1920, 1440] {
        let current = hdmirx::CurrentFormat {
            fourcc: *b"NV12",
            width,
            height: 1080,
            field: 1,
            framerate: "30/1".into(),
            colorimetry: Default::default(),
        };
        let hdmi = hdmirx::build("/dev/mock", caps.as_str(), &current, || {
            converter_preflight::resolve_from_probe(
                cerastream_hal::profile(plan.kind).capture_normalization(),
                true,
            )
        })
        .unwrap();
        let conversions = &hdmi.elements[2..hdmi.elements.len() - 2];
        if width == 1920 {
            assert!(conversions.is_empty());
        } else {
            assert_eq!(
                conversions,
                [converter.clone(), ElementSpec::new("videorate")]
            );
        }
    }
    check_previews(
        PreviewEncode::Hardware {
            factory: "mpph264enc".into(),
            properties: vec![],
        },
        converter,
        &format!("video/x-raw,width=640,height=360,format=NV12{par}"),
    );
}
