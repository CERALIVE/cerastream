//! Installed videoscale may already enable borders. A deliberately different
//! default distinguishes a property write from inherited behavior.
use super::*;
use gst::glib;

mod imp {
    use super::*;
    use gst::subclass::prelude::*;
    use std::sync::{Mutex, OnceLock};

    #[derive(Default)]
    pub struct Scale(Mutex<bool>);

    #[glib::object_subclass]
    impl ObjectSubclass for Scale {
        const NAME: &'static str = "CeraScaleWithoutDefaultBorders";
        type Type = super::Scale;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for Scale {
        fn constructed(&self) {
            self.parent_constructed();
            for name in ["sink", "src"] {
                let template = self.obj().pad_template(name).unwrap();
                let pad = gst::Pad::builder_from_template(&template)
                    .name(name)
                    .build();
                self.obj().add_pad(&pad).unwrap();
            }
        }

        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPS.get_or_init(|| vec![glib::ParamSpecBoolean::builder("add-borders").build()])
        }

        fn set_property(&self, _: usize, value: &glib::Value, _: &glib::ParamSpec) {
            *self.0.lock().unwrap() = value.get().unwrap();
        }

        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            self.0.lock().unwrap().to_value()
        }
    }

    impl GstObjectImpl for Scale {}
    impl ElementImpl for Scale {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
            Some(META.get_or_init(|| {
                gst::subclass::ElementMetadata::new(
                    "Scale fixture",
                    "Generic",
                    "Border property trial",
                    "CeraLive",
                )
            }))
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static PADS: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
            PADS.get_or_init(|| {
                [
                    ("sink", gst::PadDirection::Sink),
                    ("src", gst::PadDirection::Src),
                ]
                .map(|(name, direction)| {
                    gst::PadTemplate::new(
                        name,
                        direction,
                        gst::PadPresence::Always,
                        &gst::Caps::new_any(),
                    )
                    .unwrap()
                })
                .into()
            })
        }
    }
}

glib::wrapper! {
    pub struct Scale(ObjectSubclass<imp::Scale>) @extends gst::Element, gst::Object;
}

#[test]
fn every_leg_writes_borders_when_the_scaler_defaults_to_false() {
    const CHILD: &str = "CERASTREAM_BORDER_TRIAL";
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
    gst::init().unwrap();
    // videoconvert and videoscale can share a plugin. Load it before replacing
    // the scaler so constructing the converter cannot register the real one again.
    let _convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    gst::Registry::get().remove_feature(&gst::ElementFactory::find("videoscale").unwrap());
    gst::Element::register(None, "videoscale", gst::Rank::NONE, Scale::static_type()).unwrap();
    let control = gst::ElementFactory::make("videoscale").build().unwrap();
    assert!(!control.property::<bool>("add-borders"));
    let heads: Vec<_> = ["one", "two", "three", "return"]
        .into_iter()
        .map(|id| {
            gst::ElementFactory::make("videotestsrc")
                .name(id)
                .property("is-live", true)
                .build()
                .unwrap()
        })
        .collect();
    let mut builder = SwitchGraph::builder(SQUARE).timeout_ms(200).encoder(false);
    for head in &heads {
        builder = builder.add_leg(&head.name(), head.clone());
    }
    let graph = builder.build().unwrap();
    for head in &heads {
        let convert = downstream(head, "videotestsrc").parent_element().unwrap();
        let scale = downstream(&convert, "videoconvert")
            .parent_element()
            .unwrap();
        assert_eq!(scale.type_(), Scale::static_type());
    }
    check_switch(&graph, &heads, SQUARE);
}
