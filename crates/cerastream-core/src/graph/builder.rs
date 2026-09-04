//! The programmatic graph builder: `(PlatformProfile, SourceKind, EncodeSpec,
//! Overrides)` → [`GraphSpec`]. This module owns the build DSL ([`Ctx`], [`Seq`])
//! and the assembly/dispatch ([`build`], [`build_capture_leg`],
//! [`build_passthrough`]); the per-platform pipeline templates live in
//! [`super::templates`], one submodule per [`PlatformProfile`] behind the
//! `(platform, source)` dispatch in [`build`]. Every fixture in the golden corpus
//! is reproduced by these functions; the templates mirror the ceracoder pipelines
//! verbatim in structure (element order, caps, source identity, overlay/delay
//! placement, audio chain, and demux/decode topology).
//!
//! Encoder rate-control tuning is emitted for realization faithfulness but is not
//! part of the equivalence relation (see [`crate::graph::signature`]).

use super::device_selection::{resolve_audio_device, resolve_video_device, ProbedDevice};
use super::error::GraphError;
use super::normalization::LegNormalization;
use super::spec::{
    AudioCodec, ElementSpec, Framerate, GraphSpec, PlatformProfile, Resolution, Role, SourceKind,
    VideoCodec,
};
use super::templates::{audio_only, generic, h264parse, h265parse, jetson, n100, pqueue, rk3588};
use crate::config::AudioBackend;
use crate::sources::spec::{InputKind, SourceSpec};

/// Resolved per-build parameters shared by the templates.
///
/// `video_device` / `audio_device` are the RESOLVED device strings from
/// [`super::device_selection`] (override → probe → default), computed in
/// [`build`]; `None` means the source has no fixed capture node. Templates read
/// them verbatim and hold no device literals.
pub(crate) struct Ctx {
    pub(crate) platform: PlatformProfile,
    pub(crate) source: SourceKind,
    pub(crate) video: VideoCodec,
    pub(crate) audio: AudioCodec,
    pub(crate) audio_backend: AudioBackend,
    pub(crate) res: Option<Resolution>,
    pub(crate) fps: Option<Framerate>,
    pub(crate) audio_device: Option<String>,
    pub(crate) video_device: Option<String>,
    pub(crate) x264_speed_preset: u32,
    pub(crate) overlay: bool,
}

impl Ctx {
    pub(crate) fn gop(&self) -> u32 {
        let fps = self
            .fps
            .map_or_else(|| self.default_fps(), Framerate::fps_int);
        fps * 2
    }

    fn default_fps(&self) -> u32 {
        match (self.platform, self.source) {
            (PlatformProfile::Rk3588, SourceKind::Hdmi | SourceKind::UsbMjpeg) => 60,
            (PlatformProfile::N100, SourceKind::Decklink) => 50,
            _ => 30,
        }
    }

    pub(crate) fn audio_bitrate(&self) -> u32 {
        if self.res == Some(Resolution::P480) {
            64_000
        } else {
            128_000
        }
    }

    pub(crate) fn video_device_str(&self) -> &str {
        self.video_device.as_deref().unwrap_or_default()
    }

    pub(crate) fn audio_device_str(&self) -> &str {
        self.audio_device.as_deref().unwrap_or_default()
    }
}

/// A sequential chain helper: pushes elements and links them in order, with
/// explicit support for demux/decode branch starts and mux fan-in joins.
pub(crate) struct Seq<'g> {
    g: &'g mut GraphSpec,
    prev: Option<usize>,
    prev_pad: Option<String>,
}

impl<'g> Seq<'g> {
    pub(crate) fn new(g: &'g mut GraphSpec) -> Self {
        Self {
            g,
            prev: None,
            prev_pad: None,
        }
    }

    pub(crate) fn push(&mut self, e: ElementSpec) -> usize {
        let idx = self.g.push(e);
        if let Some(prev) = self.prev {
            let pad = self.prev_pad.take();
            self.g.link_pad(prev, pad.as_deref(), idx, None);
        }
        self.prev = Some(idx);
        idx
    }

    pub(crate) fn caps(&mut self, caps: &str) -> usize {
        self.push(ElementSpec::caps(caps))
    }

    /// Begin a new chain from an existing element's (optionally named) src pad.
    pub(crate) fn branch(&mut self, from: usize, pad: Option<&str>) {
        self.prev = Some(from);
        self.prev_pad = pad.map(str::to_string);
    }

    /// Link the current tail into `target`'s sink (request) pad, ending the chain.
    pub(crate) fn join(&mut self, target: usize) {
        if let Some(prev) = self.prev {
            let pad = self.prev_pad.take();
            self.g.link_pad(prev, pad.as_deref(), target, None);
        }
        self.prev = None;
    }
}

/// The audio encoder element factory for `codec` — the single source of truth
/// the graph builder and the engine's audio-session plan both resolve through.
/// `generic_aac` selects the libav `avenc_aac` software path over `voaacenc`.
#[must_use]
pub fn audio_encoder_element(codec: AudioCodec, generic_aac: bool) -> &'static str {
    match codec {
        AudioCodec::Opus => "opusenc",
        AudioCodec::Aac if generic_aac => "avenc_aac",
        AudioCodec::Aac => "voaacenc",
    }
}

fn mux_and_sink(g: &mut GraphSpec) -> usize {
    let mux = g.push(ElementSpec::new("mpegtsmux").named("mux", Role::Mux));
    let sink = g.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));
    g.link(mux, sink);
    mux
}

// --- public entry ----------------------------------------------------------

/// The backend [`build`] and [`build_probed`] assume for a caller that has loaded
/// no config — the golden-fixture characterization path and the `dump-pipeline`
/// diagnostic.
///
/// Spelled explicitly rather than as `AudioBackend::default()`: this is a frozen
/// property of a 126-fixture corpus transcribed from an ALSA-only engine, NOT a
/// restatement of whatever the config default happens to be. Tracking the enum
/// default silently rewrote every fixture the moment the release flipped it to
/// PipeWire. Production never reaches these entry points — the engine always calls
/// the `*_with_audio_backend` forms with the backend its config resolved.
const HISTORICAL_NO_CONFIG_AUDIO_BACKEND: AudioBackend = AudioBackend::Alsa;

/// Build a [`GraphSpec`] for the requested platform/source/encode/overrides.
///
/// # Errors
/// [`GraphError::UnsupportedSource`] if the platform does not support the source
/// (or the platform has no realizable path for the requested codec — Generic +
/// [`VideoCodec::H265`] carries no golden fixture, so it is deliberately typed
/// as unsupported rather than emit an untested `x265enc` pipeline).
pub fn build(
    platform: PlatformProfile,
    source: SourceKind,
    encode: super::spec::EncodeSpec,
    overrides: &super::spec::Overrides,
) -> Result<GraphSpec, GraphError> {
    build_with_audio_backend(
        platform,
        source,
        encode,
        overrides,
        HISTORICAL_NO_CONFIG_AUDIO_BACKEND,
    )
}

/// Build with an explicit audio capture backend.
///
/// # Errors
/// Returns [`GraphError::AudioBackendUnavailable`] when `pipewire` is selected
/// but the `pipewiresrc` factory is not installed. No ALSA fallback is attempted.
pub fn build_with_audio_backend(
    platform: PlatformProfile,
    source: SourceKind,
    encode: super::spec::EncodeSpec,
    overrides: &super::spec::Overrides,
    audio_backend: AudioBackend,
) -> Result<GraphSpec, GraphError> {
    build_with_audio_backend_probe(
        platform,
        source,
        encode,
        overrides,
        audio_backend,
        audio_factory_available,
    )
}

/// Build a [`GraphSpec`], resolving capture devices through a probe slice.
///
/// `probe: None` (the [`build`] / characterization path) uses the per-platform
/// default profile; `Some(&[ProbedDevice])` resolves each device by stable
/// identity and errors when a required device is absent.
///
/// # Errors
/// [`GraphError::UnsupportedSource`] for an unrealizable `(platform, codec)`;
/// [`GraphError::DeviceSelection`] when a supplied probe holds no device matching
/// a required capture role.
pub fn build_probed(
    platform: PlatformProfile,
    source: SourceKind,
    encode: super::spec::EncodeSpec,
    overrides: &super::spec::Overrides,
    probe: Option<&[ProbedDevice]>,
) -> Result<GraphSpec, GraphError> {
    build_probed_with_audio_backend(
        platform,
        source,
        encode,
        overrides,
        probe,
        HISTORICAL_NO_CONFIG_AUDIO_BACKEND,
    )
}

/// Probe-aware graph build with an explicit audio backend.
pub fn build_probed_with_audio_backend(
    platform: PlatformProfile,
    source: SourceKind,
    encode: super::spec::EncodeSpec,
    overrides: &super::spec::Overrides,
    probe: Option<&[ProbedDevice]>,
    audio_backend: AudioBackend,
) -> Result<GraphSpec, GraphError> {
    ensure_audio_backend_available(audio_backend, audio_factory_available)?;
    build_probed_inner(platform, source, encode, overrides, probe, audio_backend)
}

fn build_with_audio_backend_probe(
    platform: PlatformProfile,
    source: SourceKind,
    encode: super::spec::EncodeSpec,
    overrides: &super::spec::Overrides,
    audio_backend: AudioBackend,
    factory_available: impl Fn(&str) -> bool,
) -> Result<GraphSpec, GraphError> {
    ensure_audio_backend_available(audio_backend, factory_available)?;
    build_probed_inner(platform, source, encode, overrides, None, audio_backend)
}

fn build_probed_inner(
    platform: PlatformProfile,
    source: SourceKind,
    encode: super::spec::EncodeSpec,
    overrides: &super::spec::Overrides,
    probe: Option<&[ProbedDevice]>,
    audio_backend: AudioBackend,
) -> Result<GraphSpec, GraphError> {
    if super::spec::video_encoder_factory(platform, encode.video).is_none() {
        return Err(GraphError::UnsupportedSource {
            platform,
            kind: source,
        });
    }

    let video_device = resolve_video_device(platform, source, overrides, probe)?;
    let audio_device = resolve_audio_device(platform, source, overrides, probe)?;

    let ctx = Ctx {
        platform,
        source,
        video: encode.video,
        audio: encode.audio,
        audio_backend,
        res: overrides.resolution,
        fps: overrides.framerate,
        audio_device,
        video_device,
        x264_speed_preset: overrides.x264_speed_preset.unwrap_or(2),
        overlay: overrides.bitrate_overlay.unwrap_or(true),
    };

    let mut g = GraphSpec::new();
    let mux = mux_and_sink(&mut g);

    match (platform, source) {
        (_, SourceKind::AudioOnly) => audio_only(&ctx, &mut g, mux),
        (PlatformProfile::Generic, SourceKind::Camlink) => {
            generic::generic_camlink(&ctx, &mut g, mux)
        }
        (PlatformProfile::Generic, SourceKind::V4lMjpeg) => {
            generic::generic_v4l_mjpeg(&ctx, &mut g, mux)
        }
        (PlatformProfile::Generic, SourceKind::TestPattern) => {
            generic::generic_test(&ctx, &mut g, mux)
        }

        (PlatformProfile::Jetson, SourceKind::Camlink) => jetson::jetson_camlink(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::LibuvcH264) => {
            jetson::jetson_libuvc(&ctx, &mut g, mux)
        }
        (PlatformProfile::Jetson, SourceKind::UvcH265) => {
            jetson::jetson_libuvc_h265(&ctx, &mut g, mux)
        }
        (PlatformProfile::Jetson, SourceKind::V4lMjpeg) => {
            jetson::jetson_v4l_mjpeg(&ctx, &mut g, mux)
        }
        (PlatformProfile::Jetson, SourceKind::RtmpLocalhost) => {
            jetson::jetson_rtmp(&ctx, &mut g, mux)
        }
        (PlatformProfile::Jetson, SourceKind::SrtPort4000) => jetson::jetson_srt(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::TestPattern) => {
            jetson::jetson_test(&ctx, &mut g, mux)
        }

        (PlatformProfile::N100, SourceKind::LibuvcH264) => n100::n100_libuvc(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::UvcH265) => n100::n100_libuvc_h265(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::V4lMjpeg) => n100::n100_v4l_mjpeg(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::Decklink) => n100::n100_decklink(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::RtmpLocalhost) => n100::n100_rtmp(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::TestPattern) => n100::n100_test(&ctx, &mut g, mux),

        (PlatformProfile::Rk3588, SourceKind::Hdmi) => rk3588::rk_hdmi(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::LibuvcH264) => rk3588::rk_libuvc(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::UvcH265) => rk3588::rk_libuvc_h265(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::UsbMjpeg) => rk3588::rk_usb_mjpeg(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::RtmpLocalhost) => rk3588::rk_rtmp(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::SrtPort4000) => rk3588::rk_srt(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::TestPattern) => rk3588::rk_test(&ctx, &mut g, mux),

        _ => {
            return Err(GraphError::UnsupportedSource {
                platform,
                kind: source,
            })
        }
    }

    if platform == PlatformProfile::Rk3588 {
        super::silicon::audit_rk3588_graph(&g)?;
    }
    Ok(g)
}

/// Whether this image can actually capture on `backend` — the SAME check
/// [`build_with_audio_backend`] refuses on, exposed so a capability report cannot
/// promise a backend the next graph build would reject.
#[must_use]
pub fn audio_backend_available(backend: AudioBackend) -> bool {
    ensure_audio_backend_available(backend, audio_factory_available).is_ok()
}

fn ensure_audio_backend_available(
    backend: AudioBackend,
    factory_available: impl Fn(&str) -> bool,
) -> Result<(), GraphError> {
    match backend {
        AudioBackend::Alsa => Ok(()),
        AudioBackend::Pipewire if factory_available("pipewiresrc") => Ok(()),
        AudioBackend::Pipewire => Err(GraphError::AudioBackendUnavailable {
            backend,
            factory: "pipewiresrc",
        }),
    }
}

fn audio_factory_available(factory: &str) -> bool {
    #[cfg(feature = "gst")]
    {
        gstreamer::init().is_ok() && gstreamer::ElementFactory::find(factory).is_some()
    }
    #[cfg(not(feature = "gst"))]
    {
        let _ = factory;
        false
    }
}

/// Build a capture-source leg spec for the engine's input `fallbackswitch`: the
/// discovered ingest source (from [`SourceSpec::build`]) followed — for a
/// compressed family — by the runtime-selected decode ladder (`decoder`, the
/// element resolved by `cerastream_hal::decoder_selection::select_decoder`), then
/// a raw normalization tail (`convert → videoscale → videorate`) reconciled to
/// `norm.out_caps` (the switch-normalized caps every leg shares so a switch never
/// renegotiates the shared encoder).
///
/// The converter and the source `io-mode` come from `norm` rather than being
/// hardcoded, because both are platform facts with a large throughput cost: a
/// software converter and a non-native output format make the hardware encoder
/// convert a second time internally, which on a 4K60 capture is the difference
/// between keeping up and delivering single-digit fps (see
/// `cerastream_hal::CaptureNormalization`).
///
/// This is the additive per-family dispatch the engine consumes for real capture:
/// it emits neither an encoder, a mux, nor an audio chain (the engine owns the
/// shared encode tail). The per-platform aspect flows through the injected
/// `decoder` — the ladder is platform-aware, so `mppvideodec` / `qsvh264dec` /
/// `nvv4l2decoder` / `mppjpegdec` / `vajpegdec` / `jpegdec` are all selected
/// upstream. A raw family (HDMI / Cam Link) passes `decoder: None` and carries no
/// decode stage. The resulting leg is a straight chain of static pads, so the
/// engine can realize it into the live pipeline and link its tail into a
/// `fallbackswitch` sink pad.
#[must_use]
pub fn build_capture_leg(
    source: &SourceSpec,
    decoder: Option<&str>,
    norm: &LegNormalization<'_>,
) -> GraphSpec {
    let mut g = GraphSpec::new();
    let taps = source.push_into(&mut g);
    norm.stamp_source_io_mode(&mut g);
    {
        let mut s = Seq::new(&mut g);
        match &taps.video {
            Some(t) => s.branch(t.element, t.pad.as_deref()),
            None => s.branch(0, None),
        }
        match &source.kind {
            InputKind::UvcH264 { .. } => {
                s.push(h264parse());
                push_decoder(&mut s, decoder);
            }
            InputKind::UvcH265 { .. } => {
                s.push(h265parse());
                push_decoder(&mut s, decoder);
            }
            InputKind::Mjpeg { .. } => {
                s.push(ElementSpec::new("jpegparse"));
                push_decoder(&mut s, decoder);
            }
            // Raw (HDMI / Cam Link) and network families carry no decode stage.
            _ => {}
        }
        s.push(norm.converter_element());
        if norm.converter == "videoconvert" {
            s.push(ElementSpec::new("videoscale"));
        }
        s.push(ElementSpec::new("videorate"));
        s.caps(norm.out_caps);
        s.push(pqueue());
    }
    g
}

/// Append the ladder-selected decode element; a `None` decoder is a no-op (the
/// engine surfaces the typed selection error, never a `decodebin` fallback).
fn push_decoder(s: &mut Seq, decoder: Option<&str>) {
    if let Some(dec) = decoder {
        s.push(ElementSpec::new(dec));
    }
}

/// Build a same-codec PASSTHROUGH session graph for a compressed UVC capture:
/// `source → h26xparse(config-interval=-1) → queue → mpegtsmux(alignment=7) →
/// appsink`, with NO decoder and NO encoder. The parser matches the capture codec
/// (`UvcH264` → `h264parse`, `UvcH265` → `h265parse`); `config-interval=-1`
/// re-inserts in-band parameter sets at every keyframe so the muxed MPEG-TS is
/// self-describing across a mid-stream join. `alignment=7` matches the SRT egress
/// contract [`crate::graph`] uses on the transcode tail.
///
/// Returns `None` for any non-passthrough source kind (raw / MJPEG / network):
/// those MUST decode+encode, and the engine gates eligibility before ever calling
/// this — a `None` here is a programmer error, never a silent transcode.
#[must_use]
pub fn build_passthrough(source: &SourceSpec) -> Option<GraphSpec> {
    let parser = match &source.kind {
        InputKind::UvcH264 { .. } => h264parse(),
        InputKind::UvcH265 { .. } => h265parse(),
        _ => return None,
    };
    let mut g = GraphSpec::new();
    let mux = g.push(
        ElementSpec::new("mpegtsmux")
            .prop("alignment", "7")
            .named("mux", Role::Mux),
    );
    let sink = g.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));
    g.link(mux, sink);

    let taps = source.push_into(&mut g);
    {
        let mut s = Seq::new(&mut g);
        match &taps.video {
            Some(t) => s.branch(t.element, t.pad.as_deref()),
            None => s.branch(0, None),
        }
        s.push(parser);
        s.push(pqueue());
        s.join(mux);
    }
    Some(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AudioBackend;
    use crate::graph::spec::{EncodeSpec, Overrides};

    fn audio_backend_graph(backend: AudioBackend) -> GraphSpec {
        build_with_audio_backend_probe(
            PlatformProfile::Rk3588,
            SourceKind::Hdmi,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
            backend,
            |_| true,
        )
        .expect("audio backend graph builds")
    }

    #[test]
    fn the_no_config_entry_points_stay_on_alsa_when_the_config_default_moves() {
        assert_eq!(HISTORICAL_NO_CONFIG_AUDIO_BACKEND, AudioBackend::Alsa);
        assert_ne!(
            HISTORICAL_NO_CONFIG_AUDIO_BACKEND,
            AudioBackend::default(),
            "the characterization corpus must not track the config default; \
             re-spelling this as AudioBackend::default() rewrites all 126 fixtures"
        );

        let graph = build(
            PlatformProfile::Rk3588,
            SourceKind::Hdmi,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
        )
        .expect("no-config build");
        let source = graph
            .elements
            .iter()
            .find(|element| element.role == Some(Role::AudioSource))
            .expect("audio source");
        assert_eq!(source.factory, "alsasrc");
    }

    #[test]
    fn alsa_and_pipewire_change_only_the_capture_source() {
        let alsa = audio_backend_graph(AudioBackend::Alsa);
        let pipewire = audio_backend_graph(AudioBackend::Pipewire);
        let alsa_source = alsa
            .elements
            .iter()
            .position(|element| element.role == Some(Role::AudioSource))
            .expect("ALSA audio source");
        let pipewire_source = pipewire
            .elements
            .iter()
            .position(|element| element.role == Some(Role::AudioSource))
            .expect("PipeWire audio source");

        assert_eq!(alsa_source, pipewire_source);
        assert_eq!(alsa.elements[alsa_source].factory, "alsasrc");
        assert_eq!(
            alsa.elements[alsa_source].prop_value("device"),
            Some("hw:CARD=rockchiphdmiin")
        );
        assert_eq!(pipewire.elements[pipewire_source].factory, "pipewiresrc");
        assert_eq!(
            pipewire.elements[pipewire_source].prop_value("target-object"),
            Some("hw:CARD=rockchiphdmiin")
        );
        assert_eq!(
            &alsa.elements[alsa_source + 1..],
            &pipewire.elements[pipewire_source + 1..],
            "the downstream audio chain must stay byte-identical"
        );
        println!("{}", crate::graph::render_launch_string(&pipewire));
    }

    #[test]
    fn missing_pipewiresrc_is_a_typed_audio_backend_error() {
        let error = build_with_audio_backend_probe(
            PlatformProfile::Rk3588,
            SourceKind::Hdmi,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
            AudioBackend::Pipewire,
            |_| false,
        )
        .expect_err("a configured PipeWire backend must fail closed");

        assert!(matches!(
            error,
            GraphError::AudioBackendUnavailable {
                backend: AudioBackend::Pipewire,
                factory: "pipewiresrc",
            }
        ));
        println!("{error}");
    }

    fn build_uvc_h265(platform: PlatformProfile) -> GraphSpec {
        build(
            platform,
            SourceKind::UvcH265,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
        )
        .expect("uvc_h265 graph builds")
    }

    #[test]
    fn uvc_h265_graph_per_platform() {
        for platform in [
            PlatformProfile::Jetson,
            PlatformProfile::N100,
            PlatformProfile::Rk3588,
        ] {
            let g = build_uvc_h265(platform);
            assert!(
                g.role_index(Role::ProgramSink).is_some(),
                "{platform:?} uvc_h265 ends in a program appsink"
            );
            assert!(
                g.role_index(Role::Mux).is_some(),
                "{platform:?} uvc_h265 ends in a mux"
            );
            let factories = g.factories();
            assert!(
                factories.contains_key("libuvch264src"),
                "{platform:?} uvc_h265 reuses the dual-codec libuvch264src source"
            );
            assert!(
                factories.contains_key("h265parse"),
                "{platform:?} uvc_h265 parses the H.265 stream"
            );
            assert!(
                !factories.contains_key("h264parse"),
                "{platform:?} uvc_h265 carries no H.264 parser"
            );
        }
    }

    #[test]
    fn uvc_h265_input_caps_are_h265_not_h264() {
        let g = build(
            PlatformProfile::N100,
            SourceKind::UvcH265,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides {
                resolution: Some(Resolution::P1080),
                framerate: Some(Framerate::F30),
                ..Default::default()
            },
        )
        .expect("n100 uvc_h265 builds");
        assert!(
            g.elements.iter().any(|e| e
                .prop_value("caps")
                .is_some_and(|c| c == "video/x-h265,width=1920,height=1080,framerate=30/1")),
            "input negotiates video/x-h265 caps"
        );
        assert!(
            !g.elements
                .iter()
                .any(|e| e.prop_value("caps").is_some_and(|c| c.contains("x-h264"))),
            "the H.265 path negotiates no H.264 caps"
        );
    }

    fn leg_factories(g: &GraphSpec) -> Vec<&str> {
        g.elements.iter().map(|e| e.factory.as_str()).collect()
    }

    #[test]
    fn uvc_h264_capture_leg_is_source_parse_ladder_normalize() {
        let source = SourceSpec::build(InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        });
        let g = build_capture_leg(&source, Some("mppvideodec"), &software());
        let f = leg_factories(&g);

        let src = f
            .iter()
            .position(|&e| e == "libuvch264src")
            .expect("source");
        let dec = f
            .iter()
            .position(|&e| e == "mppvideodec")
            .expect("ladder decoder");
        let conv = f
            .iter()
            .position(|&e| e == "videoconvert")
            .expect("normalize");
        assert!(
            f.contains(&"h264parse"),
            "H.264 leg parses the stream: {f:?}"
        );
        assert!(
            src < dec && dec < conv,
            "source -> decode(ladder) -> normalize order: {f:?}"
        );
        assert_eq!(
            f.last(),
            Some(&"queue"),
            "leg ends in a queue to feed the switch"
        );
        assert!(
            g.elements
                .iter()
                .any(|e| e.prop_value("caps") == Some(OUT_CAPS)),
            "leg is reconciled to the switch-normalized caps"
        );
    }

    #[test]
    fn uvc_h265_capture_leg_uses_h265parse_and_injected_decoder() {
        let source = SourceSpec::build(InputKind::UvcH265 {
            index: None,
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        });
        let g = build_capture_leg(&source, Some("nvv4l2decoder"), &software());
        let f = leg_factories(&g);
        assert!(
            f.contains(&"libuvch264src"),
            "H.265 reuses the dual-codec source: {f:?}"
        );
        assert!(f.contains(&"h265parse"), "H.265 leg parses HEVC: {f:?}");
        assert!(!f.contains(&"h264parse"), "no stray H.264 parser: {f:?}");
        let dec = f
            .iter()
            .position(|&e| e == "nvv4l2decoder")
            .expect("ladder decoder");
        let conv = f
            .iter()
            .position(|&e| e == "videoconvert")
            .expect("normalize");
        assert!(dec < conv, "decode precedes normalize: {f:?}");
    }

    #[test]
    fn mjpeg_capture_leg_jpegparses_and_decodes() {
        let source = SourceSpec::build(InputKind::Mjpeg {
            device: Some("/dev/video0".into()),
            resolution: None,
            framerate: None,
        });
        let g = build_capture_leg(&source, Some("jpegdec"), &software());
        let f = leg_factories(&g);
        assert!(f.contains(&"jpegparse") && f.contains(&"jpegdec"), "{f:?}");
    }

    #[test]
    fn raw_capture_leg_has_no_parser_or_decoder() {
        let source = SourceSpec::build(InputKind::Camlink { device: None });
        let g = build_capture_leg(&source, None, &software());
        let f = leg_factories(&g);
        assert_eq!(
            f.first(),
            Some(&"v4l2src"),
            "raw leg keeps the bare v4l2 source: {f:?}"
        );
        assert!(
            !f.iter()
                .any(|&e| e.ends_with("parse") || e.ends_with("dec")),
            "a raw family carries no parse/decode stage: {f:?}"
        );
        assert!(f.contains(&"videoconvert"), "{f:?}");
    }

    const OUT_CAPS: &str = "video/x-raw,format=I420,width=640,height=480,framerate=30/1";

    fn software() -> LegNormalization<'static> {
        LegNormalization::software(OUT_CAPS)
    }

    const HARDWARE: LegNormalization<'static> = LegNormalization {
        converter: "v4l2convert",
        converter_properties: &[("output-io-mode", "dmabuf-import")],
        source_io_mode: Some("dmabuf"),
        out_caps: "video/x-raw,format=NV12,width=3840,height=2160,framerate=60000/1001",
    };

    #[test]
    fn a_hardware_normalization_replaces_the_software_converter_and_carries_its_properties() {
        // Given a raw v4l2 capture and a platform declaring a hardware converter,
        // When the leg is built,
        // Then the leg normalizes through that converter with its properties and
        // no software `videoconvert` is left in the chain.
        let source = SourceSpec::build(InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        });
        let g = build_capture_leg(&source, None, &HARDWARE);
        let f = leg_factories(&g);
        assert!(f.contains(&"v4l2convert"), "{f:?}");
        assert!(
            !f.contains(&"videoconvert"),
            "the software converter is replaced, not supplemented: {f:?}"
        );
        let converter = g
            .elements
            .iter()
            .find(|e| e.factory == "v4l2convert")
            .expect("converter");
        assert_eq!(
            converter.prop_value("output-io-mode"),
            Some("dmabuf-import"),
            "a converter without its memory contract copies through system memory"
        );
    }

    #[test]
    fn a_hardware_normalization_stamps_the_source_io_mode_that_feeds_it() {
        // Given a hardware normalization that imports dmabuf,
        // When the leg is built,
        // Then the v4l2 capture source is told to export dmabuf — without it the
        // converter has nothing to import and falls back to a per-frame copy.
        let source = SourceSpec::build(InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        });
        let g = build_capture_leg(&source, None, &HARDWARE);
        let src = g
            .elements
            .iter()
            .find(|e| e.factory == "v4l2src")
            .expect("v4l2 source");
        assert_eq!(src.prop_value("io-mode"), Some("dmabuf"));
    }

    #[test]
    fn a_software_normalization_leaves_the_source_io_mode_alone() {
        // Given the portable software normalization,
        // When the leg is built,
        // Then no io-mode is stamped — the historical shape is unchanged.
        let source = SourceSpec::build(InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        });
        let g = build_capture_leg(&source, None, &software());
        let src = g
            .elements
            .iter()
            .find(|e| e.factory == "v4l2src")
            .expect("v4l2 source");
        assert_eq!(src.prop_value("io-mode"), None);
        assert!(leg_factories(&g).contains(&"videoconvert"));
    }

    #[test]
    fn h264_passthrough_has_parser_mux_sink_and_no_decode_or_encode() {
        let source = SourceSpec::build(InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        });
        let g = build_passthrough(&source).expect("uvc h264 is a passthrough source");
        let f = leg_factories(&g);
        assert!(
            f.contains(&"libuvch264src"),
            "keeps the compressed source: {f:?}"
        );
        assert!(f.contains(&"h264parse"), "parses the H.264 stream: {f:?}");
        assert!(f.contains(&"mpegtsmux"), "muxes to MPEG-TS: {f:?}");
        assert!(f.contains(&"appsink"), "ends in the program sink: {f:?}");
        assert!(
            !f.iter().any(|&e| e.ends_with("enc")),
            "passthrough carries NO encoder: {f:?}"
        );
        assert!(
            !f.iter().any(|&e| e.ends_with("dec") || e == "decodebin"),
            "passthrough carries NO decoder: {f:?}"
        );
        assert!(
            g.role_index(Role::Encoder).is_none(),
            "no Role::Encoder in a passthrough graph"
        );
        assert!(g.role_index(Role::Mux).is_some());
        assert!(g.role_index(Role::ProgramSink).is_some());
        let parse = g
            .elements
            .iter()
            .find(|e| e.factory == "h264parse")
            .expect("parser present");
        assert_eq!(
            parse.prop_value("config-interval"),
            Some("-1"),
            "config-interval=-1 re-inserts in-band parameter sets"
        );
    }

    #[test]
    fn h265_passthrough_uses_h265parse_and_no_transcode_elements() {
        let source = SourceSpec::build(InputKind::UvcH265 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        });
        let g = build_passthrough(&source).expect("uvc h265 is a passthrough source");
        let f = leg_factories(&g);
        assert!(f.contains(&"h265parse"), "parses HEVC: {f:?}");
        assert!(!f.contains(&"h264parse"), "no stray H.264 parser: {f:?}");
        assert!(
            !f.iter().any(|&e| e.ends_with("enc") || e.ends_with("dec")),
            "no encode/decode in passthrough: {f:?}"
        );
    }

    #[test]
    fn passthrough_rejects_non_compressed_sources() {
        let raw = SourceSpec::build(InputKind::Camlink { device: None });
        assert!(
            build_passthrough(&raw).is_none(),
            "raw is not passthrough-able"
        );
        let mjpeg = SourceSpec::build(InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        });
        assert!(build_passthrough(&mjpeg).is_none(), "MJPEG must decode");
        let net = SourceSpec::build(InputKind::RtmpLocalhost);
        assert!(
            build_passthrough(&net).is_none(),
            "network must demux/decode"
        );
    }

    #[cfg(feature = "gst")]
    #[test]
    fn passthrough_graph_realizes_with_zero_encoder_elements() {
        gstreamer::init().expect("gst init");
        let source = SourceSpec::build(InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        });
        let g = build_passthrough(&source).expect("passthrough graph");

        // Realize-level check (mirrors `realize.rs`'s `ElementFactory::find`): every
        // non-source element must be an installed factory, and NONE may be an
        // encoder/decoder — so the muxed program carries the capture stream
        // untouched. Runs in CI without the custom `libuvch264src` plugin present.
        for e in &g.elements {
            if e.factory == "libuvch264src" {
                continue;
            }
            let factory = gstreamer::ElementFactory::find(&e.factory).unwrap_or_else(|| {
                panic!(
                    "passthrough element '{}' must be an installed GStreamer factory",
                    e.factory
                )
            });
            let klass = factory.klass();
            assert!(
                !klass.contains("Encoder") && !klass.contains("Decoder"),
                "passthrough element '{}' ({klass}) is an encoder/decoder — forbidden",
                e.factory
            );
        }

        // Full realize only when the custom source plugin is installed (the board);
        // it proves the realized pipeline exposes no encoder handle at all.
        if gstreamer::ElementFactory::find("libuvch264src").is_some() {
            let realized = crate::graph::RealizedGraph::realize(&g)
                .expect("passthrough graph realizes element-by-element");
            assert!(
                realized.encoder().is_none(),
                "a realized passthrough pipeline exposes no encoder handle"
            );
            assert!(realized.program_sink().is_some());
        }
    }

    #[cfg(feature = "gst")]
    #[test]
    #[ignore] // hardware-gated: requires a UVC H.265 camera + platform H.265 encoder
    fn uvc_h265_realizes_on_hardware() {
        gstreamer::init().expect("gst init");
        for platform in [
            PlatformProfile::Jetson,
            PlatformProfile::N100,
            PlatformProfile::Rk3588,
        ] {
            let g = build_uvc_h265(platform);
            crate::graph::RealizedGraph::realize(&g).unwrap_or_else(|e| {
                panic!("{platform:?} uvc_h265 pipeline must realize on its board: {e}")
            });
        }
    }
}
