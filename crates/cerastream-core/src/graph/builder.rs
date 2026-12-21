//! Typed pipeline assembly. Templates own platform shapes; runtime capture legs
//! receive resolved decoder/converter descriptors, never probe hardware here.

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
    default_fps: u32,
}

impl Ctx {
    pub(crate) fn gop(&self) -> u32 {
        self.fps.map_or(self.default_fps, Framerate::fps_int) * 2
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
    pub(crate) fn framerate(&mut self, fps: Option<Framerate>) {
        if let Some(fps) = fps {
            self.push(ElementSpec::new("videorate"));
            self.caps(&super::templates::framerate_caps(fps));
        }
    }
    pub(crate) fn branch(&mut self, from: usize, pad: Option<&str>) {
        self.prev = Some(from);
        self.prev_pad = pad.map(str::to_string);
    }
    pub(crate) fn join(&mut self, target: usize) {
        if let Some(prev) = self.prev {
            let pad = self.prev_pad.take();
            self.g.link_pad(prev, pad.as_deref(), target, None);
        }
        self.prev = None;
    }
}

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

/// Resolve devices from overrides or a stable-identity probe. Legacy platforms
/// alone retain no-probe defaults; a missing required device returns a typed error.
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
    type Shape = fn(&Ctx, &mut GraphSpec, usize);
    let (shape, default_fps, silicon): (Shape, u32, bool) = match (platform, source) {
        (_, SourceKind::AudioOnly) => (audio_only, 30, false),
        (PlatformProfile::Generic, SourceKind::Camlink) => (generic::generic_camlink, 30, false),
        (PlatformProfile::Generic, SourceKind::V4lMjpeg) => (generic::generic_v4l_mjpeg, 30, false),
        (PlatformProfile::Generic, SourceKind::TestPattern) => (generic::generic_test, 30, false),
        (PlatformProfile::Jetson, SourceKind::Camlink) => (jetson::jetson_camlink, 30, false),
        (PlatformProfile::Jetson, SourceKind::LibuvcH264) => (jetson::jetson_libuvc, 30, false),
        (PlatformProfile::Jetson, SourceKind::UvcH265) => (jetson::jetson_libuvc_h265, 30, false),
        (PlatformProfile::Jetson, SourceKind::V4lMjpeg) => (jetson::jetson_v4l_mjpeg, 30, false),
        (PlatformProfile::Jetson, SourceKind::RtmpLocalhost) => (jetson::jetson_rtmp, 30, false),
        (PlatformProfile::Jetson, SourceKind::SrtPort4000) => (jetson::jetson_srt, 30, false),
        (PlatformProfile::Jetson, SourceKind::TestPattern) => (jetson::jetson_test, 30, false),
        (PlatformProfile::N100, SourceKind::LibuvcH264) => (n100::n100_libuvc, 30, false),
        (PlatformProfile::N100, SourceKind::UvcH265) => (n100::n100_libuvc_h265, 30, false),
        (PlatformProfile::N100, SourceKind::V4lMjpeg) => (n100::n100_v4l_mjpeg, 30, false),
        (PlatformProfile::N100, SourceKind::Decklink) => (n100::n100_decklink, 50, false),
        (PlatformProfile::N100, SourceKind::RtmpLocalhost) => (n100::n100_rtmp, 30, false),
        (PlatformProfile::N100, SourceKind::TestPattern) => (n100::n100_test, 30, false),
        (PlatformProfile::Rk3588, SourceKind::Hdmi) => (rk3588::rk_hdmi, 60, true),
        (PlatformProfile::Rk3588, SourceKind::LibuvcH264) => (rk3588::rk_libuvc, 30, true),
        (PlatformProfile::Rk3588, SourceKind::UvcH265) => (rk3588::rk_libuvc_h265, 30, true),
        (PlatformProfile::Rk3588, SourceKind::UsbMjpeg) => (rk3588::rk_usb_mjpeg, 60, true),
        (PlatformProfile::Rk3588, SourceKind::RtmpLocalhost) => (rk3588::rk_rtmp, 30, true),
        (PlatformProfile::Rk3588, SourceKind::SrtPort4000) => (rk3588::rk_srt, 30, true),
        (PlatformProfile::Rk3588, SourceKind::TestPattern) => (rk3588::rk_test, 30, true),
        _ => {
            return Err(GraphError::UnsupportedSource {
                platform,
                kind: source,
            })
        }
    };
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
        default_fps,
    };
    let mut g = GraphSpec::new();
    let mux = mux_and_sink(&mut g);
    shape(&ctx, &mut g, mux);
    if silicon {
        super::silicon::audit_rk3588_graph(&g)?;
    }
    Ok(g)
}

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

/// Build a switch-ready capture leg using the caller's resolved normalization.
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
            _ => {}
        }
        s.push(norm.converter_element());
        if norm.converter == "videoconvert" {
            s.push(super::normalization::scaler("videoscale"));
        }
        s.push(ElementSpec::new("videorate"));
        s.caps(norm.out_caps);
        s.push(pqueue());
    }
    g
}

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
    let codec = match &source.kind {
        InputKind::UvcH264 { .. } => VideoCodec::H264,
        InputKind::UvcH265 { .. } => VideoCodec::H265,
        _ => return None,
    };
    let parser = ElementSpec::new(codec.info().parser_factory).prop("config-interval", "-1");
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
#[path = "builder/tests.rs"]
mod regression;
