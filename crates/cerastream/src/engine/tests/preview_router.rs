//! The RK3588 session build for every picture the engine can encode. The preview
//! branch is in the graph whenever its server runs, viewer or not. The Rockchip
//! stand-ins enforce fit and H.264 size limits. The splice and router are real.

use super::*;
use crate::engine::allocation_router::AllocationRouter;
use crate::engine::preview_encode::preview_size;
use crate::engine::session::resolve_session_encode;
use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use gst::glib;
use gstreamer_video::{self as gst_video, prelude::*};
use std::collections::BTreeMap;

type Size = (u32, u32);

/// Every program size `output_size` resolves without a feed to match.
const TIERS: [Size; 6] = [
    (640, 480),
    (852, 480),
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The pool is laid out for the picture turned on its side.
    Transposed,
    /// The buffers leave no room for the padded rows.
    Undersized,
    /// The published padding contradicts the pool's own rows.
    WrongStride,
    /// The pool may hold fewer buffers than the encoder needs.
    TooFewBuffers,
}

static FAULT: Mutex<Option<Fault>> = Mutex::new(None);

/// The Rockchip encoder's offer: DMA-BUF memory, rows and lines padded to 16.
fn propose(query: &mut gst::query::Allocation) {
    let fault = *FAULT.lock();
    let mut caps = query.caps().unwrap().to_owned();
    if fault == Some(Fault::Transposed) {
        let info = gst_video::VideoInfo::from_caps(&caps).unwrap();
        let caps = caps.make_mut();
        caps.set("width", info.height() as i32);
        caps.set("height", info.width() as i32);
    }
    let mut info = gst_video::VideoInfo::from_caps(&caps).unwrap();
    let padding = |side: u32| side.next_multiple_of(16) - side;
    let (right, bottom) = (padding(info.width()), padding(info.height()));
    let mut alignment = gst_video::VideoAlignment::new(0, bottom, 0, right, &[0; 4]);
    if fault != Some(Fault::Undersized) {
        info.align(&mut alignment).unwrap();
    }
    let size = u32::try_from(info.size()).unwrap();
    let max = u32::from(fault == Some(Fault::TooFewBuffers));
    let allocator: gst::Allocator = gstreamer_allocators::DmaBufAllocator::new().upcast();
    let params = gst::AllocationParams::default();
    let pool = gst_video::VideoBufferPool::new();
    let mut config = pool.config();
    config.set_params(Some(&caps), size, 0, 0);
    config.set_allocator(Some(&allocator), Some(&params));
    config.add_option("GstBufferPoolOptionVideoMeta");
    config.add_option("GstBufferPoolOptionVideoAlignment");
    config.set_video_alignment(&alignment);
    pool.set_config(config).unwrap();
    query.add_allocation_pool(Some(&pool), size, 2, max);
    query.add_allocation_param(Some(&allocator), params);
    let meta = gst::Structure::builder("video-meta")
        .field("padding-top", 0u32)
        .field("padding-bottom", bottom)
        .field("padding-left", 0u32)
        .field(
            "padding-right",
            if fault == Some(Fault::WrongStride) {
                0
            } else {
                right
            },
        )
        .build();
    query.add_allocation_meta::<gst_video::VideoMeta>(Some(&meta));
}

macro_rules! rockchip_stand_in {
    ($module:ident, $name:literal, $sink:literal, $src:literal) => {
        mod $module {
            use super::*;
            use gst::subclass::prelude::*;
            use std::sync::LazyLock;

            #[derive(Default)]
            pub struct Imp;

            #[glib::object_subclass]
            impl ObjectSubclass for Imp {
                const NAME: &'static str = $name;
                type Type = super::$module::Element;
                type ParentType = gst::Element;
            }

            impl ObjectImpl for Imp {
                fn properties() -> &'static [glib::ParamSpec] {
                    static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                        let number = |name| glib::ParamSpecUInt::builder(name).build();
                        vec![
                            glib::ParamSpecBoolean::builder("fit").build(),
                            glib::ParamSpecBoolean::builder("zero-copy-pkt").build(),
                            glib::ParamSpecString::builder("rc-mode").build(),
                            glib::ParamSpecString::builder("header-mode").build(),
                            number("qp-max"),
                            number("gop"),
                            number("bps"),
                            number("bitrate"),
                            number("width"),
                            number("height"),
                        ]
                    });
                    &PROPS
                }

                fn set_property(&self, _: usize, _: &glib::Value, _: &glib::ParamSpec) {}

                fn property(&self, _: usize, spec: &glib::ParamSpec) -> glib::Value {
                    spec.default_value().clone()
                }

                fn constructed(&self) {
                    self.parent_constructed();
                    let element = self.obj();
                    let sink =
                        gst::Pad::builder_from_template(&element.pad_template("sink").unwrap())
                            .query_function(|pad, parent, query| {
                                if let gst::QueryViewMut::Allocation(query) = query.view_mut() {
                                    propose(query);
                                    return true;
                                }
                                gst::Pad::query_default(pad, parent, query)
                            })
                            .build();
                    let src = gst::Pad::from_template(&element.pad_template("src").unwrap());
                    element.add_pad(&sink).unwrap();
                    element.add_pad(&src).unwrap();
                }
            }

            impl GstObjectImpl for Imp {}
            impl ElementImpl for Imp {
                fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
                    static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                        gst::subclass::ElementMetadata::new(
                            $name,
                            "Generic",
                            "Rockchip stand-in",
                            "CeraLive",
                        )
                    });
                    Some(&META)
                }

                fn pad_templates() -> &'static [gst::PadTemplate] {
                    static PADS: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                        [
                            ("sink", gst::PadDirection::Sink, $sink),
                            ("src", gst::PadDirection::Src, $src),
                        ]
                        .map(|(name, direction, caps)| {
                            gst::PadTemplate::new(
                                name,
                                direction,
                                gst::PadPresence::Always,
                                &caps.parse::<gst::Caps>().unwrap(),
                            )
                            .unwrap()
                        })
                        .into()
                    });
                    &PADS
                }
            }

            glib::wrapper! {
                pub struct Element(ObjectSubclass<Imp>) @extends gst::Element, gst::Object;
            }
        }
    };
}

rockchip_stand_in!(
    rga,
    "CeraRouterRga",
    "ANY",
    "video/x-raw,width=(int)[68,4096,2],height=(int)[68,4096,2]"
);
rockchip_stand_in!(
    h264,
    "CeraRouterH264",
    "video/x-raw,width=(int)[96,MAX],height=(int)[64,MAX]",
    "ANY"
);
rockchip_stand_in!(h265, "CeraRouterH265", "ANY", "ANY");

/// The factories are process-global, so each test runs in its own process.
fn in_own_process() -> bool {
    const CHILD: &str = "CERASTREAM_PREVIEW_ROUTER_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("CERASTREAM_ALLOW_SOFTWARE_PIXEL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return false;
    }
    gst::init().unwrap();
    for (factory, class) in [
        ("rgaconvert", rga::Element::static_type()),
        ("mpph264enc", h264::Element::static_type()),
        ("mpph265enc", h265::Element::static_type()),
    ] {
        gst::Element::register(None, factory, gst::Rank::NONE, class).unwrap();
    }
    true
}

struct Built {
    session: Session,
    caps: gst::Caps,
}

impl Built {
    fn new(codec: &str, shape: Option<&str>, program: Size) -> Result<Self, String> {
        let mut wire = serde_json::json!({
            "pipeline": "test", "codec": codec, "audio": {"mode": "none"},
            "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive"}
        });
        if let Some(shape) = shape {
            wire["picture_shape"] = shape.into();
            wire["locked_size"] = format!("{}x{}", program.0, program.1).into();
        } else if program != TIERS[0] {
            wire["resolution"] = format!("{}x{}", program.0, program.1).into();
        }
        let params = serde_json::from_value(wire).unwrap();
        let platform = HardwareKind::Rk3588;
        let engine = Engine::new(Config::default(), platform);
        engine.set_preview_publisher(tokio::sync::broadcast::channel(8).0);
        let resolved = resolve_session_encode(platform, &params).unwrap();
        assert_eq!(resolved.output.size, program);
        let caps = leg_output_caps(resolved.output, platform).parse().unwrap();
        let session = engine
            .build_transcode_session(
                &params,
                resolved,
                ("skipped", None),
                None,
                None,
                StartOrigin::Operator,
            )
            .map_err(|error| error.to_string())?;
        Ok(Self { session, caps })
    }

    fn element(&self, name: &str) -> gst::Element {
        self.session.pipeline.by_name(name).unwrap()
    }

    fn preview(&self) -> Size {
        let caps = self.element("preview_caps").property::<gst::Caps>("caps");
        let side = |name| caps.structure(0).unwrap().get::<i32>(name).unwrap() as u32;
        (side("width"), side("height"))
    }

    fn proposal(&self) -> Option<gst::query::Allocation<gst::Query>> {
        let switch = self.element(VIDEO_SWITCH_NAME);
        let encoder = self.session.encoder.as_ref().unwrap();
        for element in [encoder, &switch] {
            element.set_state(gst::State::Paused).unwrap();
        }
        let mut answers = switch.sink_pads().into_iter().map(|pad| {
            let mut query = gst::query::Allocation::new(Some(&self.caps), true);
            pad.query(&mut query).then_some(query)
        });
        let first = answers.next().unwrap();
        assert!(answers.all(|answer| answer.is_some() == first.is_some()));
        first
    }

    fn check_program_memory(&self, (width, height): Size) {
        let query = self.proposal().expect("the encoder's memory proposal");
        let (pool, size, min, max) = query.allocation_pools().next().unwrap();
        let config = pool.unwrap().config();
        let (caps, pool_size, _, _) = config.params().unwrap();
        assert_eq!(caps.as_ref(), Some(&self.caps));
        assert_eq!((pool_size, min, max), (size, 2, 0));
        let (stride, lines) = (width.next_multiple_of(16), height.next_multiple_of(16));
        assert!(size >= stride * lines * 3 / 2, "{width}x{height}: {size}");
        let alignment = config.video_alignment().unwrap();
        assert_eq!(alignment.padding_right(), stride - width);
        assert_eq!(alignment.padding_bottom(), lines - height);
    }
}

impl Drop for Built {
    fn drop(&mut self) {
        self.session.pipeline.set_state(gst::State::Null).unwrap();
        self.session.teardown();
    }
}

fn check_all(cases: impl IntoIterator<Item = (&'static str, Option<&'static str>, Size, Size)>) {
    let mut total = 0;
    let refused: Vec<_> = cases
        .into_iter()
        .filter_map(|(codec, shape, program, preview)| {
            total += 1;
            let built = match Built::new(codec, shape, program) {
                Ok(built) => built,
                Err(error) => {
                    return Some(format!(
                        "{codec} {shape:?} {program:?} {preview:?}: {error}"
                    ))
                }
            };
            assert_eq!(built.preview(), preview, "{shape:?} {program:?}");
            built.check_program_memory(program);
            None
        })
        .collect();
    assert!(
        refused.is_empty(),
        "{} of {total} refused:\n{}",
        refused.len(),
        refused.join("\n")
    );
    println!("{total} pictures built");
}

#[test]
fn every_shape_and_tier_builds_with_the_preview_branch() {
    if !in_own_process() {
        return;
    }
    let flip = |(w, h): Size| (h, w);
    let mut cases = Vec::new();
    for codec in ["h264", "h265"] {
        for program in TIERS {
            // Without a shape the preview keeps its own box, even for 4:3.
            cases.push((codec, None, program, (640, 360)));
            let wide = if program == TIERS[0] {
                (480, 360)
            } else {
                (640, 360)
            };
            cases.push((codec, Some("widescreen"), program, wide));
            cases.push((codec, Some("vertical"), flip(program), flip(wide)));
        }
        for (feed, preview) in [
            ((1440, 1080), (480, 360)),
            ((1080, 1440), (360, 480)),
            ((1620, 1080), (540, 360)),
            ((1080, 1620), (360, 540)),
            ((1080, 1080), (360, 360)),
            ((1080, 1350), (360, 450)),
            ((1920, 822), (640, 274)),
            ((886, 1920), (294, 640)),
            ((1920, 128), (640, 68)),
            ((128, 1920), (96, 640)),
            ((240, 1920), (96, 640)),
        ] {
            cases.push((codec, Some("match-feed"), feed, preview));
        }
    }
    check_all(cases);
}

#[test]
fn only_the_spliced_preview_size_and_a_sound_pool_are_routed() {
    if !in_own_process() {
        return;
    }
    let vertical = Built::new("h265", Some("vertical"), (1080, 1920)).unwrap();
    let install = |preview| {
        AllocationRouter::install(
            &vertical.session.pipeline,
            vertical.session.encoder.as_ref().unwrap(),
            &vertical.caps,
            preview,
        )
        .map(drop)
    };
    install((360, 640)).unwrap();
    for other in [(640, 360), (360, 638), (362, 640), (1080, 1920)] {
        let error = install(other).unwrap_err().to_string();
        assert!(
            error.contains("incompatible preview caps"),
            "{other:?}: {error}"
        );
    }

    for fault in [
        Fault::Transposed,
        Fault::Undersized,
        Fault::WrongStride,
        Fault::TooFewBuffers,
    ] {
        *FAULT.lock() = Some(fault);
        assert!(
            vertical.proposal().is_none(),
            "{fault:?} reached a producer"
        );
    }
    *FAULT.lock() = None;
    vertical.check_program_memory((1080, 1920));

    let filter = vertical.element("preview_caps");
    let mut caps = filter.property::<gst::Caps>("caps");
    caps.make_mut().set("width", 640);
    caps.make_mut().set("height", 360);
    filter.set_property("caps", &caps);
    assert!(vertical.proposal().is_none(), "the preview changed size");
}

#[test]
fn every_preview_size_a_matched_feed_can_produce_builds() {
    if !in_own_process() {
        return;
    }
    let mut sizes = BTreeMap::new();
    for width in (128..=3840).step_by(2) {
        for height in (128..=2160).step_by(2) {
            for program in [(width, height), (height, width)] {
                sizes.entry(preview_size(Some(program))).or_insert(program);
            }
        }
    }
    check_all(
        sizes
            .into_iter()
            .map(|(preview, program)| ("h265", Some("match-feed"), program, preview)),
    );
}
