//! The preview tee leg: a `GraphSpec` splice plus the live activation control.
//!
//! [`splice_preview`] is pure `GraphSpec` surgery (unit tested without gst): it
//! taps the raw video feeding the program encoder through a `tee`, adds a
//! scale→preview-encode→appsink branch gated by a `valve`, and taps the program
//! audio through a second `tee` into a `level` element. The program encoder
//! element itself is left byte-for-byte intact; the program *path* is re-pointed
//! through the tees, plus — for a Rockchip MPP encoder only — the format tap
//! [`super::mpp_tap`] restores, which the tee would otherwise cost it.
//!
//! [`PreviewLeg`] (gst) drives that branch on demand: idle keeps the preview
//! encoder out of PLAYING (zero cost); activating brings it up to emit access
//! units; deactivating returns it to idle.

use super::mpp_tap::{splice_program_tap, ProgramTapRequest};
use crate::graph::spec::{ElementSpec, GraphSpec, Role};
use crate::graph::GraphError;

/// Long side of the box a preview fits in, and the default preview width. A
/// portrait program turns the box, so this is not every preview's width.
pub const PREVIEW_WIDTH: u32 = 640;
/// Short side of the preview box, and the default preview height.
pub const PREVIEW_HEIGHT: u32 = 360;

/// Preview-branch bitrate target, in bits/second.
///
/// Bits/second is the one unit every encoder's descriptor can be scaled FROM —
/// encoders disagree on both the property name and the unit, and getting the
/// unit wrong is a silent 1000x error rather than a failure.
pub const PREVIEW_BITRATE_BPS: u32 = 1_500_000;

/// How the preview branch encodes. Defaults to a lightweight software x264; a
/// platform whose HAL reports a free second encode session can pass its hardware
/// encoder factory instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewEncode {
    /// `x264enc` tuned `ultrafast` + `zerolatency` (the generic / fallback path).
    X264 { speed_preset: String },
    /// A hardware encoder factory the HAL cleared for a concurrent session, plus
    /// the property writes its capability descriptor declares.
    ///
    /// The properties arrive already flattened to `(name, value)` pairs so this
    /// module never learns which platform published them; the descriptor is read
    /// at the single HAL lookup site in the engine binary. An EMPTY list builds a
    /// bare element that inherits whatever rate control the plugin defaults to —
    /// the silent misconfiguration the descriptor exists to prevent.
    Hardware {
        factory: String,
        properties: Vec<(String, String)>,
    },
}

impl Default for PreviewEncode {
    fn default() -> Self {
        PreviewEncode::X264 {
            speed_preset: "ultrafast".to_string(),
        }
    }
}

impl PreviewEncode {
    /// The GStreamer factory this selection realizes. Named beside the enum so
    /// the builder below and anything REPORTING which encoder is in the graph
    /// read the same spelling — a status field that guessed `x264enc` would start
    /// lying the day the software arm changed.
    #[must_use]
    pub fn factory(&self) -> &str {
        match self {
            PreviewEncode::X264 { .. } => "x264enc",
            PreviewEncode::Hardware { factory, .. } => factory,
        }
    }
}

/// Parameters for the spliced preview leg.
#[derive(Debug, Clone)]
pub struct PreviewLegSpec {
    pub width: u32,
    pub height: u32,
    /// Preview encoder keyframe interval (frames). Bounded low (≤0.5 s @ 30 fps)
    /// so a fresh MSE/WebCodecs consumer gets a decodable keyframe promptly — the
    /// keyframe wait dominates preview time-to-first-frame.
    pub key_int_max: u32,
    pub encode: PreviewEncode,
    /// Scaler factory supplied by the preview encoder's descriptor.
    pub scaler: &'static str,
    /// Initial valve state: `true` drops everything (idle), the default.
    pub idle: bool,
    /// Whether the capture leg already hands the program encoder its native
    /// format from a pool the encoder can import. Decides whether the MPP format
    /// tap is worth splicing — see [`super::mpp_tap`]. Defaults to `false`, the
    /// historical behaviour.
    pub program_input_is_encoder_native: bool,
}

impl Default for PreviewLegSpec {
    fn default() -> Self {
        Self {
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            key_int_max: 15,
            encode: PreviewEncode::default(),
            scaler: "videoscale",
            idle: true,
            program_input_is_encoder_native: false,
        }
    }
}

/// Names the live [`PreviewLeg`] reaches its elements by. Never collide with the
/// program graph's element names.
mod names {
    pub const VIDEO_TEE: &str = "preview_tee";
    pub const VALVE: &str = "preview_valve";
    pub const QUEUE: &str = "preview_q";
    pub const SCALE: &str = "preview_scale";
    pub const CAPS: &str = "preview_caps";
    pub const CONVERT: &str = "preview_convert";
    pub const ENCODER: &str = "preview_enc";
    pub const PARSE: &str = "preview_parse";
    pub const ANNEXB: &str = "preview_annexb";
    pub const SINK: &str = "preview_sink";
    pub const AUDIO_TEE: &str = "preview_audio_tee";
    pub const AUDIO_QUEUE: &str = "preview_audio_q";
    pub const LEVEL: &str = "preview_level";
    pub const AUDIO_FAKESINK: &str = "preview_audio_sink";
}

fn named(factory: &str, name: &str) -> ElementSpec {
    let mut e = ElementSpec::new(factory);
    e.name = Some(name.to_string());
    e
}

fn leaky_queue(name: &str) -> ElementSpec {
    named("queue", name)
        .prop("leaky", "downstream")
        .prop("max-size-buffers", "4")
        .prop("max-size-bytes", "0")
        .prop("max-size-time", "0")
        .prop("silent", "true")
}

fn preview_encoder(opts: &PreviewLegSpec) -> ElementSpec {
    match &opts.encode {
        PreviewEncode::X264 { speed_preset } => named(opts.encode.factory(), names::ENCODER)
            .prop("speed-preset", speed_preset.clone())
            .prop("tune", "zerolatency")
            .prop("key-int-max", opts.key_int_max.to_string())
            .prop("bitrate", (PREVIEW_BITRATE_BPS / 1000).to_string()),
        PreviewEncode::Hardware {
            factory,
            properties,
        } => with_properties(named(factory, names::ENCODER), properties),
    }
}

/// Fold a hardware encoder's declared property writes onto its element spec.
pub(super) fn with_properties(spec: ElementSpec, properties: &[(String, String)]) -> ElementSpec {
    properties
        .iter()
        .fold(spec, |e, (key, value)| e.prop(key, value.clone()))
}

/// Splice the preview tee leg into a built program graph. Every program element
/// is preserved; its raw-video and raw-audio links are re-pointed through tees,
/// and an MPP program encoder additionally gains the [`super::mpp_tap`] format
/// tap. Returns [`GraphError::Unsupported`] if there is no program video
/// encoder to tap.
///
/// # Errors
/// [`GraphError::Unsupported`] when the spec has no [`Role::Encoder`].
pub fn splice_preview(spec: &mut GraphSpec, opts: &PreviewLegSpec) -> Result<(), GraphError> {
    let enc = spec.role_index(Role::Encoder).ok_or_else(|| {
        GraphError::Unsupported("preview: no program video encoder to tap".into())
    })?;
    let link_pos = spec.links.iter().position(|l| l.to == enc).ok_or_else(|| {
        GraphError::Unsupported("preview: program encoder has no input link".into())
    })?;

    // Re-point `pre -> enc` to `pre -> tee`, then `tee -> enc` keeps the program.
    let tee = spec.push(named("tee", names::VIDEO_TEE).prop("allow-not-linked", "true"));
    spec.links[link_pos].to = tee;
    let encoder_factory = spec.elements[enc].factory.clone();
    let program_tail = splice_program_tap(
        spec,
        &ProgramTapRequest {
            tee,
            encoder_factory: &encoder_factory,
            input_is_encoder_native: opts.program_input_is_encoder_native,
        },
    );
    spec.link(program_tail, enc);

    let valve = spec.push(named("valve", names::VALVE).prop("drop", bool_str(opts.idle)));
    spec.link(tee, valve);
    let queue = spec.push(leaky_queue(names::QUEUE));
    spec.link(valve, queue);
    let scale = spec.push(crate::graph::normalization::scaler(opts.scaler).with_name(names::SCALE));
    spec.link(queue, scale);
    let caps = spec.push({
        let format = matches!(&opts.encode, PreviewEncode::Hardware { .. })
            .then_some(",format=NV12")
            .unwrap_or_default();
        let par = crate::graph::normalization::pixel_aspect(opts.scaler == "rgaconvert");
        let mut c = ElementSpec::caps(&format!(
            "video/x-raw,width={},height={}{}{par}",
            opts.width, opts.height, format
        ));
        c.name = Some(names::CAPS.to_string());
        c
    });
    spec.link(scale, caps);
    let encoder = spec.push(preview_encoder(opts));
    if matches!(&opts.encode, PreviewEncode::Hardware { .. }) {
        spec.link(caps, encoder);
    } else {
        let convert = spec.push(named("videoconvert", names::CONVERT));
        spec.link(caps, convert);
        spec.link(convert, encoder);
    }
    let parse = spec.push(named("h264parse", names::PARSE).prop("config-interval", "-1"));
    spec.link(encoder, parse);
    // Force Annex-B byte-stream with in-band SPS/PPS so the appsink carries
    // start-code-delimited access units — the format both the WebCodecs config
    // derivation and the sidecar MSE muxer's h264parse require. Without it x264enc
    // may negotiate `avc` (SPS/PPS in codec_data) and the MSE muxer emits nothing.
    // Mirrors the idle preview's annexb capsfilter (`build_idle_preview_spec`).
    let annexb = spec.push({
        let mut c = ElementSpec::caps("video/x-h264,stream-format=byte-stream,alignment=au");
        c.name = Some(names::ANNEXB.to_string());
        c
    });
    spec.link(parse, annexb);
    let sink = spec.push(
        named("appsink", names::SINK)
            // Audio can hold the mux in preroll while video negotiation needs
            // that mux to answer before the first frame reaches this tee.
            .prop("async", "false")
            .prop("sync", "false")
            .prop("max-buffers", "8")
            .prop("drop", "true"),
    );
    spec.link(annexb, sink);

    splice_audio_level(spec);
    Ok(())
}

fn splice_audio_level(spec: &mut GraphSpec) {
    let Some(aenc) = spec.role_index(Role::AudioEncoder) else {
        return;
    };
    let Some(link_pos) = spec.links.iter().position(|l| l.to == aenc) else {
        return;
    };
    let tee = spec.push(named("tee", names::AUDIO_TEE).prop("allow-not-linked", "true"));
    spec.links[link_pos].to = tee;
    spec.link(tee, aenc);

    let queue = spec.push(leaky_queue(names::AUDIO_QUEUE));
    spec.link(tee, queue);
    let level = spec.push(
        named("level", names::LEVEL)
            .prop("post-messages", "true")
            .prop("interval", "100000000"),
    );
    spec.link(queue, level);
    let sink = spec.push(
        named("fakesink", names::AUDIO_FAKESINK)
            .prop("sync", "false")
            .prop("async", "false"),
    );
    spec.link(level, sink);
}

fn bool_str(b: bool) -> &'static str {
    if b {
        "true"
    } else {
        "false"
    }
}

#[cfg(feature = "gst")]
pub use live::PreviewLeg;

#[cfg(feature = "gst")]
mod live {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    use super::names;
    use crate::preview::IdleMseMuxer;

    /// Live control of a realized preview branch. The "gated" elements
    /// (scale→appsink) are held below PLAYING when idle so the preview encoder
    /// costs nothing; the `valve` additionally drops flow at the tee boundary.
    pub struct PreviewLeg {
        valve: gst::Element,
        gated: Vec<gst::Element>,
        encoder: gst::Element,
        sink: gst_app::AppSink,
        active: bool,
        mse_muxer: Option<IdleMseMuxer>,
        mse_factory: Option<Box<dyn FnOnce() -> Option<IdleMseMuxer> + Send + Sync>>,
    }

    impl PreviewLeg {
        /// Reach the preview elements by name in a realized pipeline. Returns
        /// `None` if the pipeline has no spliced preview leg.
        #[must_use]
        pub fn from_pipeline(pipeline: &gst::Pipeline) -> Option<Self> {
            let valve = pipeline.by_name(names::VALVE)?;
            let gated_names = [
                names::QUEUE,
                names::SCALE,
                names::CAPS,
                names::ENCODER,
                names::PARSE,
                names::ANNEXB,
                names::SINK,
            ];
            let mut gated: Vec<gst::Element> = gated_names
                .iter()
                .filter_map(|n| pipeline.by_name(n))
                .collect();
            if gated.len() != gated_names.len() {
                return None;
            }
            if let Some(convert) = pipeline.by_name(names::CONVERT) {
                gated.insert(3, convert);
            }
            // A converter is optional only when caps link straight to the encoder.
            // Missing or detached required elements must not look like a valid idle leg.
            if std::iter::once(&valve)
                .chain(gated.iter())
                .zip(gated.iter())
                .any(|(upstream, downstream)| {
                    upstream
                        .static_pad("src")
                        .and_then(|pad| pad.peer())
                        .is_none_or(|peer| Some(peer) != downstream.static_pad("sink"))
                })
            {
                return None;
            }
            let encoder = pipeline.by_name(names::ENCODER)?;
            let sink = pipeline
                .by_name(names::SINK)?
                .dynamic_cast::<gst_app::AppSink>()
                .ok()?;
            Some(Self {
                valve,
                gated,
                encoder,
                sink,
                active: false,
                mse_muxer: None,
                mse_factory: None,
            })
        }

        /// Attach the sidecar MSE muxer whose lifetime this leg owns, so an
        /// MSE-tier client is served fMP4 during an ACTIVE stream (not only idle).
        /// Dropped with the leg when the session tears down, mirroring the idle
        /// pipeline's own muxer ownership.
        pub fn set_mse_muxer(&mut self, muxer: IdleMseMuxer) {
            self.mse_muxer = Some(muxer);
        }

        /// The optional session-owned MSE pipeline, for lifecycle diagnostics.
        #[must_use]
        pub fn mse_muxer(&self) -> Option<&IdleMseMuxer> {
            self.mse_muxer.as_ref()
        }

        pub fn set_mse_factory(
            &mut self,
            factory: Box<dyn FnOnce() -> Option<IdleMseMuxer> + Send + Sync>,
        ) {
            self.mse_factory = Some(factory);
        }

        pub fn enable_mse(&mut self) {
            if let Some(factory) = self.mse_factory.take() {
                self.mse_muxer = factory();
            }
        }

        /// Idle the leg: drop flow at the valve and hold the preview encoder
        /// subtree at NULL (locked so the parent cannot raise it). Call before
        /// the pipeline goes PLAYING for zero start-up cost.
        pub fn deactivate(&mut self) -> Result<(), crate::graph::GraphError> {
            use crate::graph::properties::CheckedPropertyExt;
            self.valve.set_property_checked("drop", true)?;
            for e in &self.gated {
                let _ = e.set_state(gst::State::Null);
                e.set_locked_state(true);
            }
            self.active = false;
            Ok(())
        }

        /// Activate the leg: bring the preview encoder subtree up to the parent's
        /// state and open the valve. Sink-first ordering avoids pushing into a
        /// not-yet-ready downstream.
        pub fn activate(&mut self) -> Result<(), crate::graph::GraphError> {
            use crate::graph::properties::CheckedPropertyExt;
            self.valve.check_property_writable("drop")?;
            for e in self.gated.iter().rev() {
                e.set_locked_state(false);
                let _ = e.sync_state_with_parent();
            }
            self.valve.set_property_checked("drop", false)?;
            self.active = true;
            Ok(())
        }

        #[must_use]
        pub fn encoder_state(&self) -> gst::State {
            self.encoder.current_state()
        }

        #[must_use]
        pub fn is_active(&self) -> bool {
            self.active
        }

        #[must_use]
        pub fn sink(&self) -> &gst_app::AppSink {
            &self.sink
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::spec::Role;

    /// A minimal program graph with a taggable video encoder — enough for
    /// [`splice_preview`] to find its tap point.
    fn program_spec() -> GraphSpec {
        let mut spec = GraphSpec::new();
        let src = spec.push(ElementSpec::new("videotestsrc"));
        let enc = spec.push(ElementSpec::new("x264enc").named("venc", Role::Encoder));
        spec.link(src, enc);
        spec
    }

    fn spliced(encode: PreviewEncode) -> ElementSpec {
        let mut spec = program_spec();
        splice_preview(
            &mut spec,
            &PreviewLegSpec {
                encode,
                ..PreviewLegSpec::default()
            },
        )
        .expect("splice");
        spec.elements
            .iter()
            .find(|e| e.name.as_deref() == Some(names::ENCODER))
            .cloned()
            .expect("the spliced leg has a preview encoder")
    }

    /// Default-off: with nothing configured the preview branch is software, with
    /// the exact property set it has always carried.
    #[test]
    fn the_default_preview_encoder_is_software_x264() {
        let encoder = spliced(PreviewEncode::default());
        assert_eq!(encoder.factory, "x264enc");
        assert_eq!(encoder.prop_value("speed-preset"), Some("ultrafast"));
        assert_eq!(encoder.prop_value("tune"), Some("zerolatency"));
        assert_eq!(encoder.prop_value("bitrate"), Some("1500"));
        assert_eq!(encoder.prop_value("key-int-max"), Some("15"));
    }

    /// The bitrate constant and the software property write must not drift apart:
    /// `x264enc bitrate` is kbit/s, so it is the bits/second target over 1000.
    #[test]
    fn the_software_bitrate_write_is_the_shared_target_in_kbit() {
        assert_eq!(PREVIEW_BITRATE_BPS, 1_500_000);
        let encoder = spliced(PreviewEncode::default());
        assert_eq!(
            encoder.prop_value("bitrate"),
            Some((PREVIEW_BITRATE_BPS / 1000).to_string().as_str())
        );
    }

    /// The whole point of carrying properties on the variant: a hardware encoder
    /// reaches the graph CONFIGURED. A bare element would inherit the plugin's
    /// own rate-control default.
    #[test]
    fn a_hardware_encoder_carries_every_declared_property() {
        let encoder = spliced(PreviewEncode::Hardware {
            factory: "fakeh264enc".to_string(),
            properties: vec![
                ("rc-mode".to_string(), "cbr".to_string()),
                ("zero-copy-pkt".to_string(), "0".to_string()),
                ("gop".to_string(), "15".to_string()),
                ("bps".to_string(), "1500000".to_string()),
            ],
        });
        assert_eq!(encoder.factory, "fakeh264enc");
        assert_eq!(encoder.name.as_deref(), Some(names::ENCODER));
        assert_eq!(encoder.prop_value("rc-mode"), Some("cbr"));
        assert_eq!(encoder.prop_value("zero-copy-pkt"), Some("0"));
        assert_eq!(encoder.prop_value("gop"), Some("15"));
        assert_eq!(encoder.prop_value("bps"), Some("1500000"));
    }

    /// Whichever encoder the branch got, the rest of the leg is identical — the
    /// Annex-B contract the WebCodecs/MSE consumers depend on is not negotiable.
    #[test]
    fn the_hardware_branch_keeps_the_annexb_parser_tail() {
        for encode in [
            PreviewEncode::default(),
            PreviewEncode::Hardware {
                factory: "fakeh264enc".to_string(),
                properties: Vec::new(),
            },
        ] {
            let mut spec = program_spec();
            splice_preview(
                &mut spec,
                &PreviewLegSpec {
                    encode,
                    ..PreviewLegSpec::default()
                },
            )
            .expect("splice");
            let parse = spec
                .elements
                .iter()
                .find(|e| e.name.as_deref() == Some(names::PARSE))
                .expect("h264parse");
            assert_eq!(parse.prop_value("config-interval"), Some("-1"));
            assert!(spec
                .elements
                .iter()
                .any(|e| e.name.as_deref() == Some(names::ANNEXB)));
        }
    }
}
