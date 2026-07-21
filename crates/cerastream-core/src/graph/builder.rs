//! The programmatic graph builder: `(PlatformProfile, SourceKind, EncodeSpec,
//! Overrides)` → [`GraphSpec`]. Every fixture in the golden corpus is reproduced
//! by this function; the per-(platform, source) templates below mirror the
//! ceracoder pipelines verbatim in structure (element order, caps, source
//! identity, overlay/delay placement, audio chain, and demux/decode topology).
//!
//! Encoder rate-control tuning is emitted for realization faithfulness but is not
//! part of the equivalence relation (see [`crate::graph::signature`]).

use super::error::GraphError;
use super::spec::{
    AudioCodec, ElementSpec, Framerate, GraphSpec, PlatformProfile, Resolution, Role, SourceKind,
    VideoCodec,
};
use crate::sources::spec::{InputKind, SourceSpec};

/// Resolved per-build parameters shared by the templates.
struct Ctx {
    platform: PlatformProfile,
    source: SourceKind,
    video: VideoCodec,
    audio: AudioCodec,
    res: Option<Resolution>,
    fps: Option<Framerate>,
    audio_device: Option<String>,
    video_device: Option<String>,
    x264_speed_preset: u32,
    overlay: bool,
}

impl Ctx {
    fn gop(&self) -> u32 {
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

    fn audio_bitrate(&self) -> u32 {
        if self.res == Some(Resolution::P480) {
            64_000
        } else {
            128_000
        }
    }
}

/// A sequential chain helper: pushes elements and links them in order, with
/// explicit support for demux/decode branch starts and mux fan-in joins.
struct Seq<'g> {
    g: &'g mut GraphSpec,
    prev: Option<usize>,
    prev_pad: Option<String>,
}

impl<'g> Seq<'g> {
    fn new(g: &'g mut GraphSpec) -> Self {
        Self {
            g,
            prev: None,
            prev_pad: None,
        }
    }

    fn push(&mut self, e: ElementSpec) -> usize {
        let idx = self.g.push(e);
        if let Some(prev) = self.prev {
            let pad = self.prev_pad.take();
            self.g.link_pad(prev, pad.as_deref(), idx, None);
        }
        self.prev = Some(idx);
        idx
    }

    fn caps(&mut self, caps: &str) -> usize {
        self.push(ElementSpec::caps(caps))
    }

    /// Begin a new chain from an existing element's (optionally named) src pad.
    fn branch(&mut self, from: usize, pad: Option<&str>) {
        self.prev = Some(from);
        self.prev_pad = pad.map(str::to_string);
    }

    /// Link the current tail into `target`'s sink (request) pad, ending the chain.
    fn join(&mut self, target: usize) {
        if let Some(prev) = self.prev {
            let pad = self.prev_pad.take();
            self.g.link_pad(prev, pad.as_deref(), target, None);
        }
        self.prev = None;
    }
}

// --- shared element constructors -------------------------------------------

const VQ: &str = "10000000000";

fn vqueue() -> ElementSpec {
    ElementSpec::new("queue")
        .prop("max-size-time", VQ)
        .prop("max-size-buffers", "1000")
        .prop("max-size-bytes", "41943040")
}

fn aqueue() -> ElementSpec {
    ElementSpec::new("queue")
        .prop("max-size-time", VQ)
        .prop("max-size-buffers", "1000")
}

fn pqueue() -> ElementSpec {
    ElementSpec::new("queue")
}

fn overlay() -> ElementSpec {
    ElementSpec::new("textoverlay")
        .prop("text", "''")
        .prop("valignment", "top")
        .prop("halignment", "right")
        .prop("font-desc", "\"Monospace, 5\"")
        .named("overlay", Role::Overlay)
}

fn identity_named(name: &str, role: Role) -> ElementSpec {
    ElementSpec::new("identity")
        .prop("signal-handoffs", "TRUE")
        .named(name, role)
}

fn drop_identity() -> ElementSpec {
    ElementSpec::new("identity").prop("drop-buffer-flags", "GST_BUFFER_FLAG_DROPPABLE")
}

fn h264parse() -> ElementSpec {
    ElementSpec::new("h264parse").prop("config-interval", "-1")
}

fn h265parse() -> ElementSpec {
    ElementSpec::new("h265parse").prop("config-interval", "-1")
}

fn nvvidconv_im() -> ElementSpec {
    ElementSpec::new("nvvidconv").prop("interpolation-method", "5")
}

// --- encoders --------------------------------------------------------------

fn x264enc(ctx: &Ctx) -> ElementSpec {
    ElementSpec::new("x264enc")
        .prop("speed-preset", ctx.x264_speed_preset.to_string())
        .prop("key-int-max", "60")
        .named("venc_kbps", Role::Encoder)
}

fn nvenc_h265(ctx: &Ctx) -> ElementSpec {
    let preset = if ctx.res == Some(Resolution::P2160) {
        2
    } else {
        4
    };
    ElementSpec::new("nvv4l2h265enc")
        .prop("control-rate", "1")
        .prop("qp-range", jetson_qp_range(ctx))
        .prop("iframeinterval", "60")
        .prop("preset-level", preset.to_string())
        .prop("maxperf-enable", "true")
        .prop("EnableTwopassCBR", "true")
        .prop("insert-sps-pps", "true")
        .named("venc_bps", Role::Encoder)
}

/// Jetson hardware H.264 encoder — mirrors HAL's `Jetson::h264_encoder`
/// (`cerastream-hal/src/profiles/jetson.rs`). Deliberately shorter static-prop
/// set than `nvenc_h265`: HAL identifies H.264 by three properties
/// (`control-rate`, `maxperf-enable`, `insert-sps-pps`) rather than seven, so
/// the builder emits the same three characteristic props here.
fn nvenc_h264(_ctx: &Ctx) -> ElementSpec {
    ElementSpec::new("nvv4l2h264enc")
        .prop("control-rate", "1")
        .prop("maxperf-enable", "true")
        .prop("insert-sps-pps", "true")
        .named("venc_bps", Role::Encoder)
}

fn jetson_qp_range(ctx: &Ctx) -> &'static str {
    if ctx.res == Some(Resolution::P480) {
        "28,50:0,50:0,50"
    } else if ctx.source == SourceKind::Camlink
        && ctx.video == VideoCodec::H265
        && ctx.fps.is_some()
    {
        "28,50:0,36:0,50"
    } else {
        "28,50:0,38:0,50"
    }
}

fn mpph265(ctx: &Ctx, with_dims: bool) -> ElementSpec {
    let mut e = ElementSpec::new("mpph265enc")
        .prop("zero-copy-pkt", "0")
        .prop("qp-max", "51")
        .prop("gop", ctx.gop().to_string());
    if with_dims {
        if let Some(res) = ctx.res {
            let (w, h) = res.dims();
            e = e.prop("width", w.to_string()).prop("height", h.to_string());
        }
    }
    e.named("venc_bps", Role::Encoder)
}

/// RK3588 hardware H.264 encoder — mirrors HAL's `Rk3588::h264_encoder`
/// (`cerastream-hal/src/profiles/rk3588.rs`). `with_dims` requests hardware
/// scaling inside the encoder (used by `rk_hdmi` where no separate scaler sits
/// in the chain); the rest of the RK3588 templates decode-scale and pass
/// `with_dims=false`, matching the `mpph265` structure.
fn mpph264(ctx: &Ctx, with_dims: bool) -> ElementSpec {
    let mut e = ElementSpec::new("mpph264enc")
        .prop("zero-copy-pkt", "0")
        .prop("qp-max", "51")
        .prop("gop", ctx.gop().to_string());
    if with_dims {
        if let Some(res) = ctx.res {
            let (w, h) = res.dims();
            e = e.prop("width", w.to_string()).prop("height", h.to_string());
        }
    }
    e.named("venc_bps", Role::Encoder)
}

fn qsvh265(ctx: &Ctx) -> ElementSpec {
    ElementSpec::new("qsvh265enc")
        .prop("gop-size", ctx.gop().to_string())
        .prop("rate-control", "1")
        .prop("target-usage", "7")
        .prop("low-latency", "true")
        .named("venc_kbps", Role::Encoder)
}

/// N100 hardware H.264 encoder — mirrors HAL's `N100::h264_encoder`
/// (`cerastream-hal/src/profiles/n100.rs`). HAL identifies H.264 by
/// `rate-control` + `target-usage` + `low-latency` only (no `gop-size`), so the
/// builder emits the same three characteristic props.
fn qsvh264(_ctx: &Ctx) -> ElementSpec {
    ElementSpec::new("qsvh264enc")
        .prop("rate-control", "1")
        .prop("target-usage", "7")
        .prop("low-latency", "true")
        .named("venc_kbps", Role::Encoder)
}

/// The hardware video encoder for the current `(platform, codec)`.
///
/// - `VideoCodec::X264` → `x264enc` on every platform (force-software H.264 —
///   preserves the golden `x264_*` fixtures).
/// - `VideoCodec::H264` → `x264enc` (Generic), `nvv4l2h264enc` (Jetson),
///   `qsvh264enc` (N100), `mpph264enc` (RK3588).
/// - `VideoCodec::H265` → `nvv4l2h265enc` (Jetson), `qsvh265enc` (N100),
///   `mpph265enc` (RK3588); Generic + H265 is rejected upfront in [`build`].
///
/// `with_dims=true` requests hardware scaling inside the RK3588 `mpp*`
/// encoders (used by `rk_hdmi`). It is a no-op on every other platform.
fn platform_video_encoder(ctx: &Ctx, with_dims: bool) -> ElementSpec {
    match (ctx.platform, ctx.video) {
        // Force-software H.264 — same element on every platform (matches the
        // jetson `x264_*` corpus, which uses `x264enc` on Jetson explicitly).
        (_, VideoCodec::X264) => x264enc(ctx),
        // Platform-preferred H.264.
        (PlatformProfile::Generic, VideoCodec::H264) => x264enc(ctx),
        (PlatformProfile::Jetson, VideoCodec::H264) => nvenc_h264(ctx),
        (PlatformProfile::N100, VideoCodec::H264) => qsvh264(ctx),
        (PlatformProfile::Rk3588, VideoCodec::H264) => mpph264(ctx, with_dims),
        // Platform-preferred H.265.
        (PlatformProfile::Jetson, VideoCodec::H265) => nvenc_h265(ctx),
        (PlatformProfile::N100, VideoCodec::H265) => qsvh265(ctx),
        (PlatformProfile::Rk3588, VideoCodec::H265) => mpph265(ctx, with_dims),
        // Rejected upfront in build() — see UnsupportedSource guard.
        (PlatformProfile::Generic, VideoCodec::H265) => {
            unreachable!("build() rejects (Generic, H265) before dispatch")
        }
    }
}

/// The elementary-stream parser that follows the video encoder — `h264parse`
/// for H.264 (both software and hardware) and `h265parse` for H.265.
fn video_parser(ctx: &Ctx) -> ElementSpec {
    match ctx.video {
        VideoCodec::X264 | VideoCodec::H264 => h264parse(),
        VideoCodec::H265 => h265parse(),
    }
}

// --- caps helpers ----------------------------------------------------------

fn raw_dims_caps(res: Resolution, nvmm: bool) -> String {
    let (w, h) = res.dims();
    let head = if nvmm {
        "video/x-raw(memory:NVMM)"
    } else {
        "video/x-raw"
    };
    format!("{head},width={w},height={h}")
}

fn framerate_caps(fps: Framerate) -> String {
    format!("video/x-raw,framerate={}", fps.fraction())
}

/// `image/jpeg[,width=…,height=…][,framerate=…]`.
fn jpeg_caps(res: Option<Resolution>, fps: Option<Framerate>) -> String {
    let mut caps = String::from("image/jpeg");
    if let Some(res) = res {
        let (w, h) = res.dims();
        caps.push_str(&format!(",width={w},height={h}"));
    }
    if let Some(fps) = fps {
        caps.push_str(&format!(",framerate={}", fps.fraction()));
    }
    caps
}

/// `video/x-h264[,width=…,height=…][,framerate=…][,profile=high]`.
fn h264_caps(
    res: Option<Resolution>,
    fps: Option<Framerate>,
    profile_high: bool,
) -> Option<String> {
    if res.is_none() && fps.is_none() {
        return None;
    }
    let mut caps = String::from("video/x-h264");
    if let Some(res) = res {
        let (w, h) = res.dims();
        caps.push_str(&format!(",width={w},height={h}"));
    }
    if let Some(fps) = fps {
        caps.push_str(&format!(",framerate={}", fps.fraction()));
    }
    if profile_high {
        caps.push_str(",profile=high");
    }
    Some(caps)
}

/// `video/x-h265[,width=…,height=…][,framerate=…]`. HEVC has no `profile=high`
/// analogue in the corpus caps form.
fn h265_caps(res: Option<Resolution>, fps: Option<Framerate>) -> Option<String> {
    if res.is_none() && fps.is_none() {
        return None;
    }
    let mut caps = String::from("video/x-h265");
    if let Some(res) = res {
        let (w, h) = res.dims();
        caps.push_str(&format!(",width={w},height={h}"));
    }
    if let Some(fps) = fps {
        caps.push_str(&format!(",framerate={}", fps.fraction()));
    }
    Some(caps)
}

// --- audio chains ----------------------------------------------------------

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

fn audio_encoder(ctx: &Ctx, generic_aac: bool) -> ElementSpec {
    let element = audio_encoder_element(ctx.audio, generic_aac);
    let bitrate = match ctx.audio {
        AudioCodec::Aac if generic_aac => "131072".to_string(),
        AudioCodec::Aac | AudioCodec::Opus => ctx.audio_bitrate().to_string(),
    };
    ElementSpec::new(element)
        .prop("bitrate", bitrate)
        .with_role(Role::AudioEncoder)
}

fn audio_parser(ctx: &Ctx) -> ElementSpec {
    match ctx.audio {
        AudioCodec::Opus => ElementSpec::new("opusparse"),
        AudioCodec::Aac => ElementSpec::new("aacparse"),
    }
}

fn alsa_src(device: &str) -> ElementSpec {
    ElementSpec::new("alsasrc")
        .prop("device", device)
        .with_role(Role::AudioSource)
}

/// alsasrc → [audio caps] → a_delay → volume → audioconvert → enc → parse → queue → mux.
fn alsa_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize, device: &str, audio_caps: Option<&str>) {
    let dev = ctx
        .audio_device
        .clone()
        .unwrap_or_else(|| device.to_string());
    let mut s = Seq::new(g);
    s.push(alsa_src(&dev));
    if let Some(caps) = audio_caps {
        s.caps(caps);
    }
    s.push(identity_named("a_delay", Role::AudioDelay));
    s.push(ElementSpec::new("volume").prop("volume", "1.0"));
    s.push(ElementSpec::new("audioconvert"));
    s.push(audio_encoder(ctx, false));
    s.push(audio_parser(ctx));
    s.push(aqueue());
    s.join(mux);
}

/// audiotestsrc → caps → enc → parse → queue → mux (no delay/volume/convert).
fn test_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let mut s = Seq::new(g);
    s.push(ElementSpec::new("audiotestsrc").with_role(Role::AudioSource));
    s.caps("audio/x-raw,channels=2,rate=48000");
    s.push(audio_encoder(ctx, false));
    s.push(audio_parser(ctx));
    s.push(aqueue());
    s.join(mux);
}

fn mux_and_sink(g: &mut GraphSpec) -> usize {
    let mux = g.push(ElementSpec::new("mpegtsmux").named("mux", Role::Mux));
    let sink = g.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));
    g.link(mux, sink);
    mux
}

// --- public entry ----------------------------------------------------------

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
    if super::spec::video_encoder_factory(platform, encode.video).is_none() {
        return Err(GraphError::UnsupportedSource {
            platform,
            kind: source,
        });
    }

    let ctx = Ctx {
        platform,
        source,
        video: encode.video,
        audio: encode.audio,
        res: overrides.resolution,
        fps: overrides.framerate,
        audio_device: overrides.audio_device.clone(),
        video_device: overrides.video_device.clone(),
        x264_speed_preset: overrides.x264_speed_preset.unwrap_or(2),
        overlay: overrides.bitrate_overlay.unwrap_or(true),
    };

    let mut g = GraphSpec::new();
    let mux = mux_and_sink(&mut g);

    match (platform, source) {
        (_, SourceKind::AudioOnly) => audio_only(&ctx, &mut g, mux),
        (PlatformProfile::Generic, SourceKind::Camlink) => generic_camlink(&ctx, &mut g, mux),
        (PlatformProfile::Generic, SourceKind::V4lMjpeg) => generic_v4l_mjpeg(&ctx, &mut g, mux),
        (PlatformProfile::Generic, SourceKind::TestPattern) => generic_test(&ctx, &mut g, mux),

        (PlatformProfile::Jetson, SourceKind::Camlink) => jetson_camlink(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::LibuvcH264) => jetson_libuvc(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::UvcH265) => jetson_libuvc_h265(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::V4lMjpeg) => jetson_v4l_mjpeg(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::RtmpLocalhost) => jetson_rtmp(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::SrtPort4000) => jetson_srt(&ctx, &mut g, mux),
        (PlatformProfile::Jetson, SourceKind::TestPattern) => jetson_test(&ctx, &mut g, mux),

        (PlatformProfile::N100, SourceKind::LibuvcH264) => n100_libuvc(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::UvcH265) => n100_libuvc_h265(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::V4lMjpeg) => n100_v4l_mjpeg(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::Decklink) => n100_decklink(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::RtmpLocalhost) => n100_rtmp(&ctx, &mut g, mux),
        (PlatformProfile::N100, SourceKind::TestPattern) => n100_test(&ctx, &mut g, mux),

        (PlatformProfile::Rk3588, SourceKind::Hdmi) => rk_hdmi(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::LibuvcH264) => rk_libuvc(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::UvcH265) => rk_libuvc_h265(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::UsbMjpeg) => rk_usb_mjpeg(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::RtmpLocalhost) => rk_rtmp(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::SrtPort4000) => rk_srt(&ctx, &mut g, mux),
        (PlatformProfile::Rk3588, SourceKind::TestPattern) => rk_test(&ctx, &mut g, mux),

        _ => {
            return Err(GraphError::UnsupportedSource {
                platform,
                kind: source,
            })
        }
    }

    Ok(g)
}

/// Build a capture-source leg spec for the engine's input `fallbackswitch`: the
/// discovered ingest source (from [`SourceSpec::build`]) followed — for a
/// compressed family — by the runtime-selected decode ladder (`decoder`, the
/// element resolved by `cerastream_hal::decoder_selection::select_decoder`), then
/// a raw normalization tail (`videoconvert → videoscale → videorate`) reconciled
/// to `out_caps` (the switch-normalized caps every leg shares so a switch never
/// renegotiates the shared encoder).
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
pub fn build_capture_leg(source: &SourceSpec, decoder: Option<&str>, out_caps: &str) -> GraphSpec {
    let mut g = GraphSpec::new();
    let taps = source.push_into(&mut g);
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
        s.push(ElementSpec::new("videoconvert"));
        s.push(ElementSpec::new("videoscale"));
        s.push(ElementSpec::new("videorate"));
        s.caps(out_caps);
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

fn push_overlay(ctx: &Ctx, s: &mut Seq) {
    if ctx.overlay {
        s.push(overlay());
        s.push(pqueue());
    }
}

// --- audio-only ------------------------------------------------------------

fn audio_only(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let dev = ctx
        .audio_device
        .clone()
        .unwrap_or_else(|| "hw:2".to_string());
    let mut s = Seq::new(g);
    s.push(alsa_src(&dev));
    s.push(ElementSpec::new("volume").prop("volume", "1.0"));
    s.push(ElementSpec::new("audioconvert"));
    s.push(
        ElementSpec::new("voaacenc")
            .prop("bitrate", "128000")
            .with_role(Role::AudioEncoder),
    );
    s.push(ElementSpec::new("aacparse"));
    s.push(aqueue());
    s.join(mux);
}

// --- generic ---------------------------------------------------------------

fn generic_camlink(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("v4l2src").with_role(Role::VideoSource));
        s.push(identity_named("v_delay", Role::VideoDelay));
        push_overlay(ctx, &mut s);
        s.push(ElementSpec::new("videoconvert"));
        s.push(x264enc(ctx));
        s.push(h264parse());
        s.push(vqueue());
        s.join(mux);
    }
    generic_audio(ctx, g, mux);
}

fn generic_v4l_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("v4l2src").with_role(Role::VideoSource));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.caps(&jpeg_caps(ctx.res, ctx.fps));
        s.push(ElementSpec::new("jpegparse"));
        s.push(ElementSpec::new("jpegdec"));
        push_overlay(ctx, &mut s);
        s.push(ElementSpec::new("videoconvert"));
        s.push(x264enc(ctx));
        s.push(h264parse());
        s.push(vqueue());
        s.join(mux);
    }
    generic_audio(ctx, g, mux);
}

fn generic_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let (w, h) = ctx.res.unwrap_or(Resolution::P1080).dims();
    let fps = ctx.fps.unwrap_or(Framerate::F30).fraction();
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("videotestsrc").with_role(Role::VideoSource));
        s.caps(&format!("video/x-raw,width={w},height={h},framerate={fps}"));
        s.push(pqueue());
        push_overlay(ctx, &mut s);
        s.push(ElementSpec::new("videoconvert"));
        s.push(x264enc(ctx));
        s.push(h264parse());
        s.push(vqueue());
        s.join(mux);
    }
    test_audio(ctx, g, mux);
}

/// Generic software audio: avenc_aac (the libav AAC ceracoder's generic path uses).
fn generic_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let dev = ctx
        .audio_device
        .clone()
        .unwrap_or_else(|| "hw:2".to_string());
    let mut s = Seq::new(g);
    s.push(alsa_src(&dev));
    s.push(identity_named("a_delay", Role::AudioDelay));
    s.push(ElementSpec::new("volume").prop("volume", "1.0"));
    s.push(ElementSpec::new("audioconvert"));
    s.push(audio_encoder(ctx, true));
    s.push(audio_parser(ctx));
    s.push(aqueue());
    s.join(mux);
}

// --- jetson ----------------------------------------------------------------

fn jetson_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    alsa_audio(ctx, g, mux, "hw:2", None);
}

fn jetson_camlink(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    if ctx.video == VideoCodec::X264 {
        jetson_camlink_x264(ctx, g, mux);
        jetson_audio(ctx, g, mux);
        return;
    }
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("v4l2src").with_role(Role::VideoSource));
        s.push(identity_named("ptsfixup", Role::PtsFixup));
        s.push(drop_identity());
        s.push(identity_named("v_delay", Role::VideoDelay));
        if let Some(fps) = ctx.fps {
            s.push(ElementSpec::new("videorate"));
            s.caps(&framerate_caps(fps));
        }
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        if let Some(res) = ctx.res {
            s.caps(&raw_dims_caps(res, true));
        }
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    jetson_audio(ctx, g, mux);
}

fn jetson_camlink_x264(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let mut s = Seq::new(g);
    s.push(ElementSpec::new("v4l2src").with_role(Role::VideoSource));
    if let Some(fps) = ctx.fps {
        s.push(ElementSpec::new("videorate"));
        s.caps(&framerate_caps(fps));
    }
    s.push(identity_named("v_delay", Role::VideoDelay));
    push_overlay(ctx, &mut s);
    s.push(nvvidconv_im());
    if let Some(res) = ctx.res {
        s.caps(&raw_dims_caps(res, true));
    }
    s.push(ElementSpec::new("nvvidconv"));
    s.push(x264enc(ctx));
    s.push(h264parse());
    s.push(vqueue());
    s.join(mux);
}

fn jetson_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("libuvch264src").with_role(Role::VideoSource));
        let split = ctx.fps.is_some_and(|f| f.fps_int() >= 50);
        let caps = if split {
            h264_caps(None, ctx.fps, false)
        } else {
            h264_caps(ctx.res, ctx.fps, false)
        };
        if let Some(caps) = caps {
            s.caps(&caps);
            s.push(vqueue());
        }
        s.push(ElementSpec::new("nvv4l2decoder"));
        s.push(nvvidconv_im());
        if split {
            if let Some(res) = ctx.res {
                s.caps(&raw_dims_caps(res, false));
            }
        }
        s.push(identity_named("v_delay", Role::VideoDelay));
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    jetson_audio(ctx, g, mux);
}

fn jetson_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("libuvch264src").with_role(Role::VideoSource));
        let split = ctx.fps.is_some_and(|f| f.fps_int() >= 50);
        let caps = if split {
            h265_caps(None, ctx.fps)
        } else {
            h265_caps(ctx.res, ctx.fps)
        };
        if let Some(caps) = caps {
            s.caps(&caps);
            s.push(vqueue());
        }
        s.push(ElementSpec::new("h265parse"));
        s.push(ElementSpec::new("nvv4l2decoder"));
        s.push(nvvidconv_im());
        if split {
            if let Some(res) = ctx.res {
                s.caps(&raw_dims_caps(res, false));
            }
        }
        s.push(identity_named("v_delay", Role::VideoDelay));
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    jetson_audio(ctx, g, mux);
}

fn jetson_v4l_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("v4l2src").with_role(Role::VideoSource));
        s.caps(&jpeg_caps(ctx.res, ctx.fps));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(
            ElementSpec::new("nvv4l2decoder")
                .prop("mjpeg", "1")
                .prop("enable-max-performance", "true"),
        );
        s.push(ElementSpec::new("nvvidconv"));
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    jetson_audio(ctx, g, mux);
}

fn jetson_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let src = g.push(
        ElementSpec::new("rtmpsrc")
            .prop("location", "rtmp://127.0.0.1/publish/live")
            .with_role(Role::VideoSource),
    );
    let demux = g.push(ElementSpec::new("flvdemux").named("demux", Role::Demux));
    g.link(src, demux);
    {
        let mut s = Seq::new(g);
        s.branch(demux, Some("video"));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(h264parse());
        s.push(ElementSpec::new("nvv4l2decoder"));
        s.push(ElementSpec::new("nvvidconv"));
        if let Some(fps) = ctx.fps {
            s.push(ElementSpec::new("videorate"));
            s.caps(&framerate_caps(fps));
        }
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    {
        let mut s = Seq::new(g);
        s.branch(demux, Some("audio"));
        s.push(ElementSpec::new("aacparse"));
        s.push(ElementSpec::new("avdec_aac"));
        s.push(identity_named("a_delay", Role::AudioDelay));
        s.push(ElementSpec::new("volume").prop("volume", "1.0"));
        s.push(ElementSpec::new("audioconvert"));
        s.push(
            ElementSpec::new("voaacenc")
                .prop("bitrate", "128000")
                .with_role(Role::AudioEncoder),
        );
        s.push(ElementSpec::new("aacparse"));
        s.push(aqueue());
        s.join(mux);
    }
}

fn jetson_srt(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let src = g.push(
        ElementSpec::new("udpsrc")
            .prop("uri", "udp://127.0.0.1:4001")
            .prop("buffer-size", "8388608")
            .with_role(Role::VideoSource),
    );
    let decode = g.push(ElementSpec::new("decodebin").named("decode", Role::Decode));
    g.link(src, decode);
    {
        let mut s = Seq::new(g);
        s.branch(decode, None);
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(ElementSpec::new("nvvidconv"));
        if let Some(fps) = ctx.fps {
            s.push(ElementSpec::new("videorate"));
            s.caps(&framerate_caps(fps));
        }
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    {
        let mut s = Seq::new(g);
        s.branch(decode, None);
        s.push(identity_named("a_delay", Role::AudioDelay));
        s.push(ElementSpec::new("volume").prop("volume", "1.0"));
        s.push(ElementSpec::new("audioconvert"));
        s.push(
            ElementSpec::new("voaacenc")
                .prop("bitrate", "128000")
                .with_role(Role::AudioEncoder),
        );
        s.push(ElementSpec::new("aacparse"));
        s.push(aqueue());
        s.join(mux);
    }
}

fn jetson_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let (w, h) = ctx.res.unwrap_or(Resolution::P1080).dims();
    let fps = ctx.fps.unwrap_or(Framerate::F30).fraction();
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("videotestsrc").with_role(Role::VideoSource));
        s.caps(&format!("video/x-raw,width={w},height={h},framerate={fps}"));
        s.push(pqueue());
        push_overlay(ctx, &mut s);
        s.push(nvvidconv_im());
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    test_audio(ctx, g, mux);
}

// --- n100 ------------------------------------------------------------------

fn n100_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    alsa_audio(
        ctx,
        g,
        mux,
        "hw:1",
        Some("audio/x-raw,rate=48000,channels=2"),
    );
}

fn n100_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("libuvch264src").with_role(Role::VideoSource));
        if let Some(caps) = h264_caps(ctx.res, ctx.fps, true) {
            s.caps(&caps);
        }
        s.push(identity_named("ptsfixup", Role::PtsFixup));
        s.push(vqueue());
        s.push(ElementSpec::new("h264parse"));
        s.push(ElementSpec::new("qsvh264dec"));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.caps("video/x-raw,format=NV12");
        s.push(ElementSpec::new("videoconvert"));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    n100_audio(ctx, g, mux);
}

fn n100_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("libuvch264src").with_role(Role::VideoSource));
        if let Some(caps) = h265_caps(ctx.res, ctx.fps) {
            s.caps(&caps);
        }
        s.push(identity_named("ptsfixup", Role::PtsFixup));
        s.push(vqueue());
        s.push(ElementSpec::new("h265parse"));
        s.push(ElementSpec::new("qsvh265dec"));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.caps("video/x-raw,format=NV12");
        s.push(ElementSpec::new("videoconvert"));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    n100_audio(ctx, g, mux);
}

fn n100_v4l_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("v4l2src").with_role(Role::VideoSource));
        s.push(identity_named("ptsfixup", Role::PtsFixup));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.caps(&jpeg_caps(ctx.res, ctx.fps));
        s.push(ElementSpec::new("vajpegdec"));
        s.caps("video/x-raw,format=NV12");
        s.push(ElementSpec::new("videoconvert"));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    n100_audio(ctx, g, mux);
}

fn n100_decklink(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(
            ElementSpec::new("decklinkvideosrc")
                .prop("device-number", "0")
                .prop("connection", "sdi")
                .prop("mode", "14")
                .prop("video-format", "8bit-yuv")
                .with_role(Role::VideoSource),
        );
        s.push(identity_named("ptsfixup", Role::PtsFixup));
        s.push(drop_identity());
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(ElementSpec::new("videoconvert"));
        s.caps("video/x-raw,format=I420");
        s.push(ElementSpec::new("vapostproc"));
        s.caps("video/x-raw,format=NV12");
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    n100_audio(ctx, g, mux);
}

fn n100_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let src = g.push(
        ElementSpec::new("rtmpsrc")
            .prop("location", "rtmp://127.0.0.1/publish/live")
            .with_role(Role::VideoSource),
    );
    let demux = g.push(ElementSpec::new("flvdemux").named("demux", Role::Demux));
    g.link(src, demux);
    let fps = ctx.fps.unwrap_or(Framerate::F25);
    {
        let mut s = Seq::new(g);
        s.branch(demux, Some("video"));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(ElementSpec::new("h264parse"));
        s.push(ElementSpec::new("qsvh264dec"));
        s.push(ElementSpec::new("videorate"));
        s.caps(&format!(
            "video/x-raw,framerate={},format=NV12",
            fps.fraction()
        ));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    {
        let mut s = Seq::new(g);
        s.branch(demux, Some("audio"));
        s.push(ElementSpec::new("aacparse"));
        s.push(ElementSpec::new("avdec_aac"));
        s.push(identity_named("a_delay", Role::AudioDelay));
        s.push(ElementSpec::new("audioconvert"));
        s.push(
            ElementSpec::new("voaacenc")
                .prop("bitrate", "128000")
                .with_role(Role::AudioEncoder),
        );
        s.push(ElementSpec::new("aacparse"));
        s.push(aqueue());
        s.join(mux);
    }
}

fn n100_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let (w, h) = ctx.res.unwrap_or(Resolution::P1080).dims();
    let fps = ctx.fps.unwrap_or(Framerate::F30).fraction();
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("videotestsrc").with_role(Role::VideoSource));
        s.caps(&format!(
            "video/x-raw,width={w},height={h},framerate={fps},format=NV12"
        ));
        s.push(pqueue());
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    test_audio(ctx, g, mux);
}

// --- rk3588 ----------------------------------------------------------------

fn rk_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize, device: &str) {
    alsa_audio(ctx, g, mux, device, None);
}

fn rk_hdmi(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let device = ctx
        .video_device
        .clone()
        .unwrap_or_else(|| "/dev/hdmirx".to_string());
    {
        let mut s = Seq::new(g);
        s.push(
            ElementSpec::new("v4l2src")
                .prop("device", device)
                .with_role(Role::VideoSource),
        );
        s.push(identity_named("ptsfixup", Role::PtsFixup));
        s.push(drop_identity());
        s.push(identity_named("v_delay", Role::VideoDelay));
        if let Some(fps) = ctx.fps {
            s.push(ElementSpec::new("videorate"));
            s.caps(&framerate_caps(fps));
        }
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, true));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    rk_audio(ctx, g, mux, "hw:CARD=rockchiphdmiin");
}

fn rk_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(
            ElementSpec::new("libuvch264src")
                .prop("index", "0")
                .with_role(Role::VideoSource),
        );
        let split = ctx.fps.is_some_and(|f| f.fps_int() >= 50);
        let caps = if split {
            h264_caps(None, ctx.fps, false)
        } else {
            h264_caps(ctx.res, ctx.fps, false)
        };
        if let Some(caps) = caps {
            s.caps(&caps);
        }
        s.push(vqueue());
        let mut dec = ElementSpec::new("mppvideodec").prop("format", "11");
        if split {
            if let Some(res) = ctx.res {
                let (w, h) = res.dims();
                dec = dec
                    .prop("width", w.to_string())
                    .prop("height", h.to_string());
            }
        }
        s.push(dec);
        s.push(identity_named("v_delay", Role::VideoDelay));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    rk_audio(ctx, g, mux, "hw:5");
}

fn rk_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    {
        let mut s = Seq::new(g);
        s.push(
            ElementSpec::new("libuvch264src")
                .prop("index", "0")
                .with_role(Role::VideoSource),
        );
        let split = ctx.fps.is_some_and(|f| f.fps_int() >= 50);
        let caps = if split {
            h265_caps(None, ctx.fps)
        } else {
            h265_caps(ctx.res, ctx.fps)
        };
        if let Some(caps) = caps {
            s.caps(&caps);
        }
        s.push(vqueue());
        s.push(ElementSpec::new("h265parse"));
        let mut dec = ElementSpec::new("mppvideodec").prop("format", "11");
        if split {
            if let Some(res) = ctx.res {
                let (w, h) = res.dims();
                dec = dec
                    .prop("width", w.to_string())
                    .prop("height", h.to_string());
            }
        }
        s.push(dec);
        s.push(identity_named("v_delay", Role::VideoDelay));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    rk_audio(ctx, g, mux, "hw:5");
}

fn rk_usb_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let device = ctx
        .video_device
        .clone()
        .unwrap_or_else(|| "/dev/usb_capture".to_string());
    {
        let mut s = Seq::new(g);
        s.push(
            ElementSpec::new("v4l2src")
                .prop("device", device)
                .with_role(Role::VideoSource),
        );
        s.caps(&jpeg_caps(ctx.res, ctx.fps));
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(ElementSpec::new("mppjpegdec"));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    rk_audio(ctx, g, mux, "hw:CARD=usbaudio");
}

fn rk_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let src = g.push(
        ElementSpec::new("rtmpsrc")
            .prop("location", "rtmp://127.0.0.1/publish/live")
            .with_role(Role::VideoSource),
    );
    let demux = g.push(ElementSpec::new("flvdemux").named("demux", Role::Demux));
    g.link(src, demux);
    let fps = ctx.fps.unwrap_or(Framerate::F30);
    {
        let mut s = Seq::new(g);
        s.branch(demux, Some("video"));
        s.push(vqueue());
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(ElementSpec::new("h264parse"));
        s.push(ElementSpec::new("mppvideodec"));
        s.push(ElementSpec::new("videorate"));
        s.caps(&format!(
            "video/x-raw,framerate={},format=NV12",
            fps.fraction()
        ));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.join(mux);
    }
    {
        let mut s = Seq::new(g);
        s.branch(demux, Some("audio"));
        s.push(vqueue());
        s.push(ElementSpec::new("aacparse"));
        s.push(ElementSpec::new("avdec_aac"));
        s.push(identity_named("a_delay", Role::AudioDelay));
        s.push(ElementSpec::new("audioconvert"));
        s.push(
            ElementSpec::new("voaacenc")
                .prop("bitrate", "128000")
                .with_role(Role::AudioEncoder),
        );
        s.push(ElementSpec::new("aacparse"));
        s.join(mux);
    }
}

fn rk_srt(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let src = g.push(
        ElementSpec::new("udpsrc")
            .prop("uri", "udp://127.0.0.1:4001")
            .prop("buffer-size", "8388608")
            .with_role(Role::VideoSource),
    );
    let decode = g.push(ElementSpec::new("decodebin").named("decode", Role::Decode));
    g.link(src, decode);
    let fps = ctx.fps.unwrap_or(Framerate::F30);
    {
        let mut s = Seq::new(g);
        s.branch(decode, None);
        s.push(vqueue());
        s.push(identity_named("v_delay", Role::VideoDelay));
        s.push(ElementSpec::new("videorate"));
        s.caps(&format!(
            "video/x-raw,framerate={},format=NV12",
            fps.fraction()
        ));
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.join(mux);
    }
    {
        let mut s = Seq::new(g);
        s.branch(decode, None);
        s.push(vqueue());
        s.push(identity_named("a_delay", Role::AudioDelay));
        s.push(ElementSpec::new("audioconvert"));
        s.push(
            ElementSpec::new("voaacenc")
                .prop("bitrate", "128000")
                .with_role(Role::AudioEncoder),
        );
        s.push(ElementSpec::new("aacparse"));
        s.join(mux);
    }
}

fn rk_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let (w, h) = ctx.res.unwrap_or(Resolution::P1080).dims();
    let fps = ctx.fps.unwrap_or(Framerate::F30).fraction();
    {
        let mut s = Seq::new(g);
        s.push(ElementSpec::new("videotestsrc").with_role(Role::VideoSource));
        s.caps(&format!(
            "video/x-raw,width={w},height={h},framerate={fps},format=NV12"
        ));
        s.push(pqueue());
        push_overlay(ctx, &mut s);
        s.push(platform_video_encoder(ctx, false));
        s.push(video_parser(ctx));
        s.push(vqueue());
        s.join(mux);
    }
    test_audio(ctx, g, mux);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::spec::{EncodeSpec, Overrides};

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
            index: Some(0),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        });
        let g = build_capture_leg(&source, Some("mppvideodec"), OUT_CAPS);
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
        let g = build_capture_leg(&source, Some("nvv4l2decoder"), OUT_CAPS);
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
        let g = build_capture_leg(&source, Some("jpegdec"), OUT_CAPS);
        let f = leg_factories(&g);
        assert!(f.contains(&"jpegparse") && f.contains(&"jpegdec"), "{f:?}");
    }

    #[test]
    fn raw_capture_leg_has_no_parser_or_decoder() {
        let source = SourceSpec::build(InputKind::Camlink { device: None });
        let g = build_capture_leg(&source, None, OUT_CAPS);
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

    #[test]
    fn h264_passthrough_has_parser_mux_sink_and_no_decode_or_encode() {
        let source = SourceSpec::build(InputKind::UvcH264 {
            index: Some(0),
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
            index: Some(0),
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
            index: Some(0),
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
