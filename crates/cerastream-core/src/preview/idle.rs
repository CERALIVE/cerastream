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
use crate::graph::normalization::LegNormalization;
use crate::graph::spec::{ElementSpec, GraphSpec, Role};
use crate::sources::SourceSpec;

use super::leg::{
    with_properties, PreviewEncode, PREVIEW_BITRATE_BPS, PREVIEW_HEIGHT, PREVIEW_WIDTH,
};

/// Parameters for the standalone idle-preview pipeline. Mirrors the fields of
/// [`super::leg::PreviewLegSpec`] that matter for a linear (non-spliced) pipeline;
/// there is no `idle` valve flag because the idle pipeline is torn down rather
/// than gated.
#[derive(Debug, Clone)]
pub struct IdlePreviewSpec {
    pub width: u32,
    pub height: u32,
    /// Preview encoder keyframe interval (frames) — keeps a fresh consumer's
    /// keyframe-first wait bounded (≤0.5 s @ 30 fps), matching the spliced
    /// preview leg so idle and streaming MSE preview share the same low latency.
    pub key_int_max: u32,
    pub encode: PreviewEncode,
}

impl Default for IdlePreviewSpec {
    fn default() -> Self {
        Self {
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            key_int_max: 15,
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
    let hardware = matches!(&opts.encode, PreviewEncode::Hardware { .. });
    let par = crate::graph::normalization::pixel_aspect(hardware);
    let out_caps = format!(
        "video/x-raw,width={},height={}{}{par}",
        opts.width,
        opts.height,
        if hardware { ",format=NV12" } else { "" }
    );
    let normalization = if hardware {
        LegNormalization {
            converter: "rgaconvert",
            converter_properties: &[],
            source_io_mode: Some("dmabuf"),
            out_caps: &out_caps,
        }
    } else {
        LegNormalization::software(&out_caps)
    };
    let mut g = build_capture_leg(source, decoder, &normalization);
    // `build_capture_leg` terminates in its tail queue; append the encode chain
    // onto it. (The leg is a static linear chain, so the last element is the tail.)
    let tail = g.elements.len() - 1;

    let encoder = g.push(idle_preview_encoder(opts));
    g.link(tail, encoder);
    let parse = g.push(ElementSpec::new("h264parse").prop("config-interval", "-1"));
    g.link(encoder, parse);
    // Force Annex-B byte-stream with in-band SPS/PPS (config-interval=-1) so the
    // appsink carries start-code-delimited access units — the wire format the
    // WebCodecs config derivation (`webcodecs_from_keyframe`) and the browser
    // decoder expect. Without this the encoder negotiates `avc` (SPS/PPS in
    // codec_data) and the preview never derives a config. This same Annex-B
    // stream also feeds the standalone MSE muxer (`mse_muxer_spec`) off-pipeline,
    // so the capture path never carries the fMP4 muxer's startup latency.
    let annexb = g.push(ElementSpec::caps(
        "video/x-h264,stream-format=byte-stream,alignment=au",
    ));
    g.link(parse, annexb);
    // Declared `ProgramSink` so `RealizedGraph::program_sink()` recovers it — the
    // idle pipeline reuses the same realizer as the program graph.
    let sink = g.push(
        ElementSpec::new("appsink")
            .named("appsink", Role::ProgramSink)
            .prop("sync", "false")
            .prop("max-buffers", "8")
            .prop("drop", "true"),
    );
    g.link(annexb, sink);
    g
}

/// Build the standalone MSE-muxer pipeline spec: `appsrc → h264parse → mp4mux →
/// appsink`. It is fed the SAME Annex-B access units the capture pipeline's
/// WebCodecs appsink emits and produces the fragmented-MP4 an MSE `SourceBuffer`
/// consumes. It runs as its OWN non-live pipeline so the fMP4 muxer's fragment
/// buffering and aggregator startup never stall live capture or the WebCodecs
/// tier — the reason it is not a `tee` branch of the capture graph.
#[must_use]
pub fn mse_muxer_spec() -> GraphSpec {
    let mut g = GraphSpec::new();
    let src = g.push(
        ElementSpec::new("appsrc")
            .with_name("mse_src")
            .prop("is-live", "false")
            .prop("format", "time")
            .prop("do-timestamp", "false")
            .prop(
                "caps",
                "video/x-h264,stream-format=byte-stream,alignment=au",
            ),
    );
    let parse = g.push(ElementSpec::new("h264parse"));
    g.link(src, parse);
    let mux = g.push(
        ElementSpec::new("mp4mux")
            .prop("fragment-duration", "250")
            .prop("streamable", "true"),
    );
    g.link(parse, mux);
    let sink = g.push(
        ElementSpec::new("appsink")
            .with_name("mse_appsink")
            .prop("sync", "false")
            // `async=false`: the muxer is a headless non-live pipeline with no
            // operator watching its bus, so the appsink must not gate the
            // PAUSED→PLAYING transition on a preroll buffer — otherwise it deadlocks
            // in PAUSED (mp4mux never aggregates → never prerolls → never PLAYING).
            .prop("async", "false")
            .prop("max-buffers", "16")
            .prop("drop", "false"),
    );
    g.link(mux, sink);
    g
}

/// The idle preview encoder element: a lightweight software x264 by default
/// (`ultrafast` + `zerolatency`, fixed low bitrate — cheap enough to run on an SBC
/// while idle), or a HAL-cleared hardware factory. Deliberately software by
/// default so the idle path never contends for the single hardware encode session
/// the program path may want.
///
/// The `preview_encode` config knob deliberately does NOT reach here: it selects
/// the LIVE branch's encoder only. Nothing constructs a hardware idle spec today,
/// but the hardware arm honours its declared properties anyway, so the arm can
/// never become the bare-element trap the live branch had.
fn idle_preview_encoder(opts: &IdlePreviewSpec) -> ElementSpec {
    match &opts.encode {
        PreviewEncode::X264 { speed_preset } => ElementSpec::new("x264enc")
            .prop("speed-preset", speed_preset.clone())
            .prop("tune", "zerolatency")
            .prop("key-int-max", opts.key_int_max.to_string())
            .prop("bitrate", (PREVIEW_BITRATE_BPS / 1000).to_string()),
        PreviewEncode::Hardware {
            factory,
            properties,
        } => with_properties(ElementSpec::new(factory), properties),
    }
}

#[cfg(feature = "gst")]
pub use live::{IdleMseMuxer, IdlePreviewPipeline, PlayOutcome};

#[cfg(feature = "gst")]
mod live;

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
    fn rk3588_idle_preview_defaults_to_hardware_without_software_pixel_elements() {
        let source = SourceSpec::build(InputKind::Mjpeg {
            device: Some("/dev/video1".to_string()),
            resolution: None,
            framerate: None,
        });
        let options = IdlePreviewSpec {
            encode: PreviewEncode::Hardware {
                factory: "hardware-preview-encoder".to_string(),
                properties: vec![("gop".to_string(), "15".to_string())],
            },
            ..IdlePreviewSpec::default()
        };

        let graph = build_idle_preview_spec(&source, Some("mppjpegdec"), &options);

        assert!(graph
            .elements
            .iter()
            .any(|element| element.factory == "hardware-preview-encoder"));
        assert!(graph
            .elements
            .iter()
            .any(|element| element.factory == "rgaconvert"));
        for banned in ["videoconvert", "videoscale", "x264enc", "jpegdec"] {
            assert!(
                !graph
                    .elements
                    .iter()
                    .any(|element| element.factory == banned),
                "RK3588 idle preview must not contain {banned}"
            );
        }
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
    fn encoded_output_is_annexb_byte_stream_for_webcodecs() {
        // The appsink must carry start-code-delimited Annex-B with in-band SPS/PPS,
        // or WebCodecs config derivation fails and the browser cannot decode.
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
            caps.iter()
                .any(|c| c.contains("video/x-h264") && c.contains("stream-format=byte-stream")),
            "idle preview must force Annex-B byte-stream on the encoded output, got caps: {caps:?}"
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
            caps.iter()
                .any(|c| c.contains("width=640") && c.contains("height=360")),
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
        // Every non-terminal element is the `from` of some link. The two appsinks
        // (WebCodecs + MSE) are the terminals; every other element must feed
        // downstream — no dangling elements across the tee'd graph.
        for (i, e) in g.elements.iter().enumerate() {
            if e.factory != "appsink" {
                assert!(
                    g.links.iter().any(|l| l.from == i),
                    "element {i} ({}) has no outgoing link",
                    e.factory
                );
            }
        }
    }

    #[test]
    fn mse_muxer_spec_is_appsrc_to_mp4mux_to_appsink() {
        let g = mse_muxer_spec();
        let src = g
            .elements
            .iter()
            .find(|e| e.factory == "appsrc" && e.name.as_deref() == Some("mse_src"))
            .expect("the MSE muxer is fed by a named appsrc");
        assert_eq!(
            src.prop_value("caps"),
            Some("video/x-h264,stream-format=byte-stream,alignment=au"),
            "the appsrc takes the same Annex-B the WebCodecs appsink emits"
        );
        assert!(
            g.elements.iter().any(|e| e.factory == "mp4mux"),
            "the MSE muxer needs an fMP4 muxer"
        );
        let sink = g
            .elements
            .iter()
            .find(|e| e.factory == "appsink" && e.name.as_deref() == Some("mse_appsink"))
            .expect("the MSE muxer terminates in an appsink named mse_appsink");
        assert_eq!(sink.name.as_deref(), Some("mse_appsink"));
    }
}
