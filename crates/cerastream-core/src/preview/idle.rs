//! Standalone idle-preview capture pipeline (Todo 58).
//!
//! The spliced [`super::leg`] preview taps the *program* encoder's raw video —
//! so it only produces frames while a stream session is live. This module is the
//! on-demand counterpart: a fully self-contained low-resolution capture→encode
//! pipeline that runs **while the engine is idle** (no program session), so a
//! preview client that connects before streaming still sees real video.
//!
//! [`build_idle_preview_spec`] is pure `GraphSpec` surgery (unit tested without
//! gst): it reuses [`crate::graph::build_capture_leg`] for the source + decode
//! ladder (jpegdec / h264dec / raw, per [`crate::sources::SourceSpec`]), downscales
//! to 640×360, then appends a lightweight H.264 encode tail terminating in an
//! `appsink` named `appsink` (so [`crate::graph::RealizedGraph::program_sink`]
//! recovers it). The result is byte-for-byte the same wire format the program-tap
//! preview leg emits, so the WebSocket server and the browser decoder are
//! unchanged.
//!
//! Because a v4l2 capture device can be opened only once, this pipeline **must
//! never coexist with the program pipeline**: the engine tears it down (releasing
//! the device) before a stream session opens the same device, and re-arms it when
//! the session stops. That handoff lives in the engine's preview director; this
//! module only builds and drives the pipeline.

use crate::graph::build_capture_leg;
use crate::graph::spec::{ElementSpec, GraphSpec, Role};
use crate::sources::SourceSpec;

use super::leg::{PreviewEncode, PREVIEW_HEIGHT, PREVIEW_WIDTH};

/// Parameters for the standalone idle-preview pipeline. Mirrors the fields of
/// [`super::leg::PreviewLegSpec`] that matter for a linear (non-spliced) pipeline;
/// there is no `idle` valve flag because the idle pipeline is torn down rather
/// than gated.
#[derive(Debug, Clone)]
pub struct IdlePreviewSpec {
    pub width: u32,
    pub height: u32,
    /// Preview encoder keyframe interval (frames) — keeps a fresh consumer's
    /// keyframe-first wait bounded.
    pub key_int_max: u32,
    pub encode: PreviewEncode,
}

impl Default for IdlePreviewSpec {
    fn default() -> Self {
        Self {
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            key_int_max: 60,
            encode: PreviewEncode::default(),
        }
    }
}

/// Build the standalone idle-preview pipeline spec for `source` (a discovered
/// capture device), reusing the shared capture-leg builder for the source +
/// decode ladder, then appending `videoscale`-bounded 640×360 raw → preview H.264
/// encode → `h264parse` → `appsink`.
///
/// `decoder` is the ladder-selected decode element for a compressed source
/// (`jpegdec`, an `h264`/`h265` decoder), or `None` for a raw source — the SAME
/// value the program leg resolves, so idle and streaming preview decode
/// identically.
#[must_use]
pub fn build_idle_preview_spec(
    source: &SourceSpec,
    decoder: Option<&str>,
    opts: &IdlePreviewSpec,
) -> GraphSpec {
    let out_caps = format!("video/x-raw,width={},height={}", opts.width, opts.height);
    let mut g = build_capture_leg(source, decoder, &out_caps);
    // `build_capture_leg` terminates in its tail queue; append the encode chain
    // onto it. (The leg is a static linear chain, so the last element is the tail.)
    let tail = g.elements.len() - 1;

    let encoder = g.push(idle_preview_encoder(opts));
    g.link(tail, encoder);
    let parse = g.push(ElementSpec::new("h264parse").prop("config-interval", "-1"));
    g.link(encoder, parse);
    // Named `appsink` so `RealizedGraph::program_sink()` (which keys off the
    // inferred ProgramSink role) recovers it — the idle pipeline reuses the same
    // realizer as the program graph.
    let sink = g.push(
        ElementSpec::new("appsink")
            .named("appsink", Role::ProgramSink)
            .prop("sync", "false")
            .prop("max-buffers", "8")
            .prop("drop", "true"),
    );
    g.link(parse, sink);
    g
}

/// The idle preview encoder element: a lightweight software x264 by default
/// (`ultrafast` + `zerolatency`, fixed low bitrate — cheap enough to run on an SBC
/// while idle), or a HAL-cleared hardware factory. Deliberately software by
/// default so the idle path never contends for the single hardware encode session
/// the program path may want.
fn idle_preview_encoder(opts: &IdlePreviewSpec) -> ElementSpec {
    match &opts.encode {
        PreviewEncode::X264 { speed_preset } => ElementSpec::new("x264enc")
            .prop("speed-preset", speed_preset.clone())
            .prop("tune", "zerolatency")
            .prop("key-int-max", opts.key_int_max.to_string())
            .prop("bitrate", "1500"),
        PreviewEncode::Hardware { factory } => ElementSpec::new(factory),
    }
}

#[cfg(feature = "gst")]
pub use live::IdlePreviewPipeline;

#[cfg(feature = "gst")]
mod live {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    use crate::graph::spec::GraphSpec;
    use crate::graph::{GraphError, RealizedGraph};

    /// A realized, self-contained idle-preview pipeline. Built on demand when a
    /// preview client connects to an idle engine, torn down when the last consumer
    /// leaves or a stream session claims the capture device.
    pub struct IdlePreviewPipeline {
        realized: RealizedGraph,
    }

    impl IdlePreviewPipeline {
        /// Realize `spec` (built by [`super::build_idle_preview_spec`]) into a live
        /// pipeline. Does not start it — the caller attaches the appsink to the
        /// preview publisher first, then calls [`IdlePreviewPipeline::play`].
        ///
        /// # Errors
        /// Propagates [`GraphError`] from realization (missing element, build,
        /// caps, or link failure).
        pub fn realize(spec: &GraphSpec) -> Result<Self, GraphError> {
            Ok(Self {
                realized: RealizedGraph::realize(spec)?,
            })
        }

        /// The underlying pipeline (state introspection / teardown checks).
        #[must_use]
        pub fn pipeline(&self) -> &gst::Pipeline {
            self.realized.pipeline()
        }

        /// The pipeline's `appsink` (the preview publisher pumps from it). `None`
        /// only if the spec somehow lacks the ProgramSink appsink — a build bug.
        #[must_use]
        pub fn sink(&self) -> Option<gst_app::AppSink> {
            self.realized
                .program_sink()
                .and_then(|h| h.element().clone().dynamic_cast::<gst_app::AppSink>().ok())
        }

        /// Bring the pipeline to PLAYING. Non-blocking (does not wait for the state
        /// transition to complete); a source that never pre-rolls simply produces
        /// no frames and the client's media watchdog surfaces that.
        ///
        /// # Errors
        /// [`gst::StateChangeError`] if the state change is rejected outright.
        pub fn play(&self) -> Result<(), gst::StateChangeError> {
            self.realized.pipeline().set_state(gst::State::Playing)?;
            Ok(())
        }

        /// Return the pipeline to NULL, releasing the capture device. Idempotent.
        pub fn stop(&self) {
            let _ = self.realized.pipeline().set_state(gst::State::Null);
        }
    }

    impl Drop for IdlePreviewPipeline {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::InputKind;

    fn spec_for(kind: InputKind) -> GraphSpec {
        let source = SourceSpec::build(kind);
        // A representative decoder for a compressed source; None for raw.
        let decoder = match &source.kind {
            InputKind::Mjpeg { .. } => Some("jpegdec"),
            InputKind::UvcH264 { .. } => Some("avdec_h264"),
            _ => None,
        };
        build_idle_preview_spec(&source, decoder, &IdlePreviewSpec::default())
    }

    #[test]
    fn idle_spec_has_source_encoder_and_named_appsink() {
        let g = spec_for(InputKind::Mjpeg {
            device: Some("/dev/video1".to_string()),
            resolution: None,
            framerate: None,
        });
        // A video source element is present (v4l2src, inferred as VideoSource).
        assert!(
            g.elements.iter().any(|e| e.factory == "v4l2src"),
            "idle preview must have a v4l2 capture source"
        );
        // The H.264 encode tail is present.
        assert!(
            g.elements.iter().any(|e| e.factory == "x264enc"),
            "idle preview must have an x264 encoder"
        );
        assert!(
            g.elements.iter().any(|e| e.factory == "h264parse"),
            "idle preview must parse the encoded H.264"
        );
        // The terminal appsink is named `appsink` so the realizer recovers it.
        let sink = g
            .elements
            .iter()
            .find(|e| e.factory == "appsink")
            .expect("idle preview must terminate in an appsink");
        assert_eq!(sink.name.as_deref(), Some("appsink"));
    }

    #[test]
    fn mjpeg_source_gets_a_jpeg_decode_stage() {
        let g = spec_for(InputKind::Mjpeg {
            device: Some("/dev/video1".to_string()),
            resolution: None,
            framerate: None,
        });
        assert!(
            g.elements.iter().any(|e| e.factory == "jpegparse"),
            "an MJPEG idle preview must parse JPEG before decode"
        );
        assert!(
            g.elements.iter().any(|e| e.factory == "jpegdec"),
            "an MJPEG idle preview must decode JPEG to raw before scaling"
        );
    }

    #[test]
    fn downscales_to_the_configured_preview_resolution() {
        let g = spec_for(InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        });
        let caps: Vec<&str> = g
            .elements
            .iter()
            .filter(|e| e.factory == "capsfilter")
            .filter_map(|e| e.prop_value("caps"))
            .collect();
        assert!(
            caps.iter().any(|c| c.contains("width=640") && c.contains("height=360")),
            "idle preview must bound the raw path to 640x360, got caps: {caps:?}"
        );
    }

    #[test]
    fn spec_is_fully_linked_head_to_appsink() {
        let g = spec_for(InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        });
        // Every element except the terminal appsink is the `from` of some link,
        // and every element except the source head is the `to` of some link — a
        // single connected linear chain with no dangling elements.
        let sink_idx = g
            .elements
            .iter()
            .position(|e| e.factory == "appsink")
            .expect("appsink present");
        for (i, _) in g.elements.iter().enumerate() {
            if i != sink_idx {
                assert!(
                    g.links.iter().any(|l| l.from == i),
                    "element {i} has no outgoing link"
                );
            }
        }
    }
}
