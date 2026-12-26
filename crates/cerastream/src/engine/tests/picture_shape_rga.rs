use super::*;
use crate::engine::{capture::hdmirx, composition, converter_preflight};
use gst::glib;
use std::sync::atomic::{AtomicUsize, Ordering};

static CONSTRUCTIONS: AtomicUsize = AtomicUsize::new(0);

#[test]
fn first_rga_plan_initializes_the_registry_before_the_property_trial() {
    const CHILD: &str = "CERASTREAM_FIRST_RGA_PLAN";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let caps = leg_output_caps(&output(), HardwareKind::Rk3588);
    assert!(gst::ElementFactory::find("videotestsrc").is_some());
    let fit = gst::ElementFactory::make("rgaconvert")
        .build()
        .is_ok_and(|element| element.find_property("fit").is_some());
    let par = if fit { ",pixel-aspect-ratio=1/1" } else { "" };
    assert_eq!(
        caps,
        format!("video/x-raw,format=NV12{par},width=1920,height=1080,framerate=30/1")
    );
}

mod imp {
    use super::*;
    use gst::subclass::prelude::*;
    use std::sync::OnceLock;

    pub struct Converter(std::sync::Mutex<bool>);

    impl Default for Converter {
        fn default() -> Self {
            CONSTRUCTIONS.fetch_add(1, Ordering::SeqCst);
            Self(std::sync::Mutex::new(false))
        }
    }

    pub struct Legacy;

    impl Default for Legacy {
        fn default() -> Self {
            CONSTRUCTIONS.fetch_add(1, Ordering::SeqCst);
            Self
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Legacy {
        const NAME: &'static str = "CeraLegacyConverter";
        type Type = super::Legacy;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for Legacy {}
    impl GstObjectImpl for Legacy {}
    impl ElementImpl for Legacy {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            Converter::metadata()
        }
    }

    #[derive(Default)]
    pub struct Decoder;

    #[glib::object_subclass]
    impl ObjectSubclass for Decoder {
        const NAME: &'static str = "CeraJpegDecoder";
        type Type = super::Decoder;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for Decoder {}
    impl GstObjectImpl for Decoder {}
    impl ElementImpl for Decoder {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
            Some(META.get_or_init(|| {
                gst::subclass::ElementMetadata::new(
                    "JPEG fixture",
                    "Codec/Decoder/Image/Hardware",
                    "Stands in for the hardware decoder",
                    "CeraLive",
                )
            }))
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static SINK: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
            SINK.get_or_init(|| {
                let caps = gst::Caps::new_empty_simple("image/jpeg");
                let (sink, always) = (gst::PadDirection::Sink, gst::PadPresence::Always);
                vec![gst::PadTemplate::new("sink", sink, always, &caps).unwrap()]
            })
        }
    }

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

glib::wrapper! {
    pub struct Legacy(ObjectSubclass<imp::Legacy>) @extends gst::Element, gst::Object;
}

glib::wrapper! {
    pub struct Decoder(ObjectSubclass<imp::Decoder>) @extends gst::Element, gst::Object;
}

/// Without bars the picture would be stretched, so the camera is asked for the size that is
/// set, and refuses it.
#[test]
fn a_camera_with_only_four_by_three_sizes_needs_a_converter_that_adds_bars() {
    use crate::engine::capture::{capture_leg_spec, orientation, CaptureIntent, CaptureLegBuild};
    use cerastream_core::sources::{CapsEntry, DiscoveredDevice};
    const CASE: &str = "CERASTREAM_BARS_TRIAL";
    let Ok(case) = std::env::var(CASE) else {
        for case in ["legacy", "fit"] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CASE, case)
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{case}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return;
    };
    gst::init().unwrap();
    let fit = case == "fit";
    let converter = if fit {
        Converter::static_type()
    } else {
        Legacy::static_type()
    };
    for (factory, class) in [
        ("rgaconvert", converter),
        ("mppjpegdec", Decoder::static_type()),
    ] {
        gst::Element::register(None, factory, gst::Rank::PRIMARY, class).unwrap();
    }
    let camera = DiscoveredDevice::video("front", "front").with_caps_entries(vec![CapsEntry::new(
        "image/jpeg",
    )
    .dims(1440, 1080)
    .framerate("30/1")]);
    let params = serde_json::from_value(serde_json::json!({
        "pipeline":"usb_mjpeg","input_id":"front","resolution":"1920x1080","framerate":30,
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000}
    }))
    .unwrap();
    let mut requested = crate::engine::session::resolve_overrides(&params).unwrap();
    let planned =
        orientation::configure(HardwareKind::Rk3588, &params, Some(&camera), &mut requested)
            .unwrap();
    let build = CaptureLegBuild {
        out_caps: &leg_output_caps(&output(), HardwareKind::Rk3588),
        intent: CaptureIntent::Explicit(graph::SourceKind::UsbMjpeg),
        selected: Some("front"),
        overrides: &requested,
        plan: PlatformPlan::new(HardwareKind::Rk3588),
        video: graph::VideoCodec::H264,
        input_mode: None,
    };
    let leg = capture_leg_spec(&build, &camera).unwrap();
    let asked = leg.elements.iter().find_map(|e| e.prop_value("caps"));
    let width = if fit { 1440 } else { 1920 };
    assert_eq!(
        asked,
        Some(format!("image/jpeg,width={width},height=1080,framerate=30/1").as_str())
    );
    assert_eq!(planned.map(|mode| mode.size), fit.then_some((1440, 1080)));
}

/// What a backup is asked for beside a 720p stream with 30 fps, on a board whose converter adds bars
/// (`fit`) or stretches the picture. Without bars it must not send a picture of another shape.
#[test]
fn a_backup_opens_at_a_size_of_another_shape_only_with_bars() {
    use crate::engine::capture::{capture_leg_spec, CaptureIntent, CaptureLegBuild};
    use cerastream_core::graph::Framerate;
    use cerastream_core::sources::{CapsEntry, DiscoveredDevice};
    const CASE: &str = "CERASTREAM_BACKUP_BARS_TRIAL";
    let Ok(case) = std::env::var(CASE) else {
        for case in ["legacy", "fit"] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CASE, case)
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{case}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return;
    };
    gst::init().unwrap();
    let fit = case == "fit";
    let converter = if fit {
        Converter::static_type()
    } else {
        Legacy::static_type()
    };
    for (factory, class) in [
        ("rgaconvert", converter),
        ("mppjpegdec", Decoder::static_type()),
    ] {
        gst::Element::register(None, factory, gst::Rank::PRIMARY, class).unwrap();
    }
    let session = Overrides {
        resolution: Some(Resolution::P720),
        framerate: Some(Framerate::F30),
        ..Default::default()
    };
    let build = CaptureLegBuild {
        out_caps: &leg_output_caps(&session, HardwareKind::Rk3588),
        intent: CaptureIntent::Explicit(graph::SourceKind::UsbMjpeg),
        selected: Some("front"),
        overrides: &session,
        plan: PlatformPlan::new(HardwareKind::Rk3588),
        video: graph::VideoCodec::H264,
        input_mode: None,
    };
    let asked = |sizes: &[(u32, u32)]| {
        let mode = |&(w, h)| CapsEntry::new("image/jpeg").dims(w, h).framerate("30/1");
        let camera = DiscoveredDevice::video("rear", "rear")
            .with_caps_entries(sizes.iter().map(mode).collect());
        let leg = capture_leg_spec(&build, &camera).unwrap();
        let caps = leg.elements.iter().find_map(|e| e.prop_value("caps"));
        caps.unwrap().to_owned()
    };
    let at = |w, h| format!("image/jpeg,width={w},height={h},framerate=30/1");
    let own = if fit { at(640, 480) } else { at(1920, 1080) };
    assert_eq!(asked(&[(1920, 1080), (640, 480)]), own);
    assert_eq!(asked(&[(1920, 1080)]), at(1920, 1080));
    // It does not have 720p, so it refuses that and stays closed.
    let own = if fit { at(960, 720) } else { at(1280, 720) };
    assert_eq!(asked(&[(1440, 1080), (960, 720)]), own);
    assert_eq!(asked(&[(1280, 720), (640, 480)]), at(1280, 720));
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
        (Legacy::static_type(), "", ElementSpec::new("rgaconvert"))
    };
    gst::Element::register(None, "rgaconvert", gst::Rank::NONE, class).unwrap();
    // Each child process has a fresh registry and LazyLock. No graph is
    // realized here: the property trial is the only reason to construct RGA.
    switching::switch_sequence();
    assert_eq!(CONSTRUCTIONS.load(Ordering::SeqCst), 0);
    check_lock_admission(fit);
    let leg = check_plans(fit, par, &converter);
    assert_eq!(CONSTRUCTIONS.load(Ordering::SeqCst), 1);
    switching::switch_sequence();
    assert_eq!(check_plans(fit, par, &converter), leg);
    assert_eq!(CONSTRUCTIONS.load(Ordering::SeqCst), 1);
    let element = make_from_spec(&leg.elements[1]).unwrap();
    graph::apply_properties(&element, &leg.elements[1]).unwrap();
    assert_eq!(
        element
            .find_property("fit")
            .map(|_| element.property::<bool>("fit")),
        fit.then_some(true)
    );
    assert_eq!(CONSTRUCTIONS.load(Ordering::SeqCst), 2);
    let engine = crate::engine::Engine::new(
        cerastream_core::config::Config::default(),
        HardwareKind::Rk3588,
    );
    let tokens = engine.capabilities_impl().unwrap().features.unwrap();
    assert_eq!(
        tokens.iter().filter(|t| *t == "source-orientation").count(),
        usize::from(fit)
    );
}

fn check_plans(fit: bool, par: &str, expected_converter: &ElementSpec) -> GraphSpec {
    let converter = expected_converter.clone();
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
    let mut frozen = include_str!("../../../../cerastream-core/tests/fixtures/render-freeze/rk3588__h265_test_pattern.pipeline")
        .replace("h265", "h264");
    if fit {
        frozen = frozen
            .replace(" rgaconvert\n", " rgaconvert fit=true\n")
            .replace("format=NV12\n#7", "format=NV12,pixel-aspect-ratio=1/1\n#7");
    }
    assert_eq!(graph::render_launch_string(&template), frozen);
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
    graphs::program(plan, &caps, &converter);
    let leg = capture(&caps);
    if !fit {
        assert_eq!(
            graph::render_launch_string(&leg),
            include_str!("../../../tests/fixtures/assembly-freeze/Rk3588-capture-camlink.pipeline")
        );
    }
    assert_eq!(leg.elements[1], converter);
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
        graphs::linear(
            &capture(&target),
            vec![
                ElementSpec::new("v4l2src")
                    .with_role(Role::VideoSource)
                    .prop("device", "/dev/video1")
                    .prop("io-mode", "dmabuf"),
                converter.clone(),
                ElementSpec::new("videorate"),
                ElementSpec::caps(&target),
                ElementSpec::new("queue"),
            ],
        );
    }
    for (width, height, fps) in [
        (1920, 1080, "30/1"),
        (1440, 1080, "30/1"),
        (1920, 1200, "30/1"),
        (1920, 1080, "60/1"),
    ] {
        let current = hdmirx::CurrentFormat {
            fourcc: *b"NV12",
            width,
            height,
            field: 1,
            framerate: fps.into(),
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
        if (width, height, fps) == (1920, 1080, "30/1") {
            assert!(conversions.is_empty());
            check_hdmi(&hdmi, &current, &caps, &[]);
        } else {
            assert_eq!(
                conversions,
                [converter.clone(), ElementSpec::new("videorate")]
            );
            check_hdmi(
                &hdmi,
                &current,
                &caps,
                &[converter.clone(), ElementSpec::new("videorate")],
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
    leg
}

fn check_hdmi(
    graph: &GraphSpec,
    current: &hdmirx::CurrentFormat,
    caps: &str,
    conversions: &[ElementSpec],
) {
    let mut output = caps.parse::<gst::Caps>().unwrap();
    let color = if caps.contains("format=BGRA") {
        "1:1:5:1"
    } else {
        "bt709"
    };
    output.make_mut().set("colorimetry", color);
    output.make_mut().set("interlace-mode", "progressive");
    let input = format!("video/x-raw,format=NV12,width={},height={},framerate={},interlace-mode=progressive,colorimetry=bt709",
        current.width, current.height, current.framerate).parse::<gst::Caps>().unwrap();
    let mut expected = vec![
        ElementSpec::new("v4l2src")
            .with_role(Role::VideoSource)
            .prop("device", "/dev/mock")
            .prop("io-mode", "dmabuf"),
        ElementSpec::caps(&input.to_string()),
    ];
    expected.extend_from_slice(conversions);
    expected.extend([
        ElementSpec::caps(&output.to_string()),
        ElementSpec::new("queue"),
    ]);
    graphs::linear(graph, expected);
}

#[test]
fn hdmi_rejects_invalid_geometry_and_keeps_transforms_before_the_rate_filter() {
    use cerastream_ipc::error::CaptureCause::{
        InterlacedUnsupported, NegotiationFailed, SoftwarePixelPathRejected, UnsupportedFormat,
    };
    let native = hdmirx::CurrentFormat {
        fourcc: *b"NV12",
        width: 1920,
        height: 1080,
        field: 1,
        framerate: "30/1".into(),
        colorimetry: Default::default(),
    };
    let caps = "video/x-raw,format=NV12,width=1920,height=1080,framerate=30/1";
    let profile = cerastream_hal::profile(HardwareKind::Rk3588);
    let convert = || converter_preflight::resolve_from_probe(profile.capture_normalization(), true);
    let build = |current: &hdmirx::CurrentFormat, target: &str| {
        hdmirx::build("/dev/mock", target, current, convert)
    };
    // Positive boundary of the graph builder, not a hardware mode claim.
    let minimum = hdmirx::CurrentFormat {
        width: 1,
        height: 1,
        framerate: "1/1".into(),
        colorimetry: hdmirx::Colorimetry {
            colorspace: 3,
            ..Default::default()
        },
        ..native
    };
    let min_caps = "video/x-raw,format=NV12,width=1,height=1,framerate=1/1";
    check_hdmi(&build(&minimum, min_caps).unwrap(), &minimum, min_caps, &[]);
    let overlay = caps.replace("NV12", "BGRA");
    check_hdmi(
        &build(&native, &overlay).unwrap(),
        &native,
        &overlay,
        &[
            ElementSpec::new("rgaconvert"),
            ElementSpec::new("videorate"),
        ],
    );
    for (width, height, framerate) in [
        (0, 1080, "30/1"),
        (1920, 0, "30/1"),
        (1920, 1080, "0/1"),
        (1920, 1080, "30/0"),
        (1920, 1080, "-1/1"),
        (1920, 1080, "30/-2"),
        (1920, 1080, "30"),
        (1920, 1080, "x/1"),
        (1920, 1080, "30/x"),
        (u32::MAX, 1080, "30/1"),
        (1920, u32::MAX, "30/1"),
    ] {
        let current = hdmirx::CurrentFormat {
            width,
            height,
            framerate: framerate.into(),
            ..native.clone()
        };
        assert_eq!(build(&current, caps), Err(NegotiationFailed));
    }
    for field in 0..=10 {
        if field != 1 {
            let current = hdmirx::CurrentFormat {
                field,
                ..native.clone()
            };
            let cause = if (2..=9).contains(&field) {
                InterlacedUnsupported
            } else {
                NegotiationFailed
            };
            assert_eq!(build(&current, caps), Err(cause));
        }
    }
    for invalid in [
        "video/x-raw,width=1920",
        "video/x-raw,format=NV12,height=[1,1080]",
        "video/x-raw;video/x-raw",
        "bad caps",
    ] {
        assert_eq!(build(&native, invalid), Err(NegotiationFailed));
    }
    assert_eq!(
        build(&native, &format!("{caps},interlace-mode=interleaved")),
        Err(InterlacedUnsupported)
    );
    let transform = || hdmirx::Target {
        out_caps: caps,
        transform_properties: &[("rotation", "180")],
    };
    let software = || {
        converter_preflight::resolve_from_probe(
            cerastream_hal::CaptureNormalization::SOFTWARE_I420,
            true,
        )
    };
    assert_eq!(
        hdmirx::build("/dev/mock", transform(), &native, software),
        Err(UnsupportedFormat)
    );
    let scaled = hdmirx::CurrentFormat {
        width: 1440,
        ..native.clone()
    };
    assert_eq!(
        hdmirx::build("/dev/mock", caps, &scaled, software),
        Err(SoftwarePixelPathRejected)
    );
    let graph = hdmirx::build("/dev/mock", transform(), &native, || {
        let mut decl = convert()?;
        decl.converter_properties = &[("crop-x", "16")];
        Ok(decl)
    })
    .unwrap();
    check_hdmi(
        &graph,
        &native,
        caps,
        &[
            ElementSpec::new("rgaconvert")
                .prop("crop-x", "16")
                .prop("rotation", "180"),
            ElementSpec::new("videorate"),
        ],
    );
}

fn check_lock_admission(fit: bool) {
    use crate::engine::session::{
        resolve_session_encode, resolve_session_encode_with_audio_backend,
    };
    use cerastream_core::config::AudioBackend;
    use cerastream_core::sources::{CapsEntry, DiscoveredDevice};
    use cerastream_ipc::messages::{PictureShape, StartParams};
    let mut params: StartParams = serde_json::from_value(serde_json::json!({
        "pipeline":"libuvch264","codec":"h265",
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000}
    }))
    .unwrap();
    for (w, h) in [(1920, 1080), (1280, 720)] {
        let camera =
            DiscoveredDevice::video("camera", "usb").with_caps_entries(vec![CapsEntry::new(
                "video/x-h265",
            )
            .dims(w, h)
            .framerate("30/1")]);
        let legacy = resolve_session_encode_with_audio_backend(
            HardwareKind::Rk3588,
            &params,
            AudioBackend::Alsa,
            Some(&camera),
        )
        .unwrap();
        assert_eq!(legacy.output.size, (w, h));
    }
    params.picture_shape = Some(PictureShape::Vertical);
    let vertical = resolve_session_encode(HardwareKind::Rk3588, &params);
    if fit {
        let resolved = vertical.unwrap();
        assert_eq!(resolved.output.size, (1080, 1920));
        let encoder = &resolved.base.elements[resolved.base.role_index(Role::Encoder).unwrap()];
        assert_eq!(encoder.prop_value("width"), Some("1080"));
        assert_eq!(encoder.prop_value("height"), Some("1920"));
    } else {
        assert!(matches!(
            vertical,
            Err(cerastream_ipc::error::EngineError::ParamsInvalid(_))
        ));
    }
}
