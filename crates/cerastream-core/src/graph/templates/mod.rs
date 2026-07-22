//! Per-platform pipeline templates and the shared element vocabulary they are
//! written in. Each `(PlatformProfile, SourceKind)` dispatch arm in
//! [`crate::graph::builder::build`] resolves to one template function in the
//! platform submodule below; the templates emit their chains through the shared
//! element constructors, caps helpers, audio chains, and encoders defined here.
//!
//! This module was extracted from the monolithic `builder.rs` (device-quality
//! wave 2, todo 10) as a pure, behavior-frozen code move: the templates mirror
//! the ceracoder pipelines verbatim in structure (element order, caps, source
//! identity, overlay/delay placement, audio chain, and demux/decode topology),
//! and every launch-string fixture in `tests/fixtures/pipeline-matrix/` is
//! reproduced byte-for-byte.

pub(crate) mod encoders;
pub(crate) mod generic;
pub(crate) mod jetson;
pub(crate) mod n100;
pub(crate) mod rk3588;

use crate::graph::builder::{audio_encoder_element, Ctx, Seq};
use crate::graph::spec::{AudioCodec, ElementSpec, Framerate, GraphSpec, Resolution, Role};

// --- shared element constructors -------------------------------------------

const VQ: &str = "10000000000";

pub(crate) fn vqueue() -> ElementSpec {
    ElementSpec::new("queue")
        .prop("max-size-time", VQ)
        .prop("max-size-buffers", "1000")
        .prop("max-size-bytes", "41943040")
}

pub(crate) fn aqueue() -> ElementSpec {
    ElementSpec::new("queue")
        .prop("max-size-time", VQ)
        .prop("max-size-buffers", "1000")
}

pub(crate) fn pqueue() -> ElementSpec {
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

pub(crate) fn identity_named(name: &str, role: Role) -> ElementSpec {
    ElementSpec::new("identity")
        .prop("signal-handoffs", "TRUE")
        .named(name, role)
}

pub(crate) fn drop_identity() -> ElementSpec {
    ElementSpec::new("identity").prop("drop-buffer-flags", "GST_BUFFER_FLAG_DROPPABLE")
}

pub(crate) fn h264parse() -> ElementSpec {
    ElementSpec::new("h264parse").prop("config-interval", "-1")
}

pub(crate) fn h265parse() -> ElementSpec {
    ElementSpec::new("h265parse").prop("config-interval", "-1")
}

pub(crate) fn nvvidconv_im() -> ElementSpec {
    ElementSpec::new("nvvidconv").prop("interpolation-method", "5")
}

// --- caps helpers ----------------------------------------------------------

pub(crate) fn raw_dims_caps(res: Resolution, nvmm: bool) -> String {
    let (w, h) = res.dims();
    let head = if nvmm {
        "video/x-raw(memory:NVMM)"
    } else {
        "video/x-raw"
    };
    format!("{head},width={w},height={h}")
}

pub(crate) fn framerate_caps(fps: Framerate) -> String {
    format!("video/x-raw,framerate={}", fps.fraction())
}

/// `image/jpeg[,width=…,height=…][,framerate=…]`.
pub(crate) fn jpeg_caps(res: Option<Resolution>, fps: Option<Framerate>) -> String {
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
pub(crate) fn h264_caps(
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
pub(crate) fn h265_caps(res: Option<Resolution>, fps: Option<Framerate>) -> Option<String> {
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

pub(crate) fn alsa_src(device: &str) -> ElementSpec {
    ElementSpec::new("alsasrc")
        .prop("device", device)
        .with_role(Role::AudioSource)
}

/// alsasrc → [audio caps] → a_delay → volume → audioconvert → enc → parse → queue → mux.
pub(crate) fn alsa_audio(
    ctx: &Ctx,
    g: &mut GraphSpec,
    mux: usize,
    device: &str,
    audio_caps: Option<&str>,
) {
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
pub(crate) fn test_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let mut s = Seq::new(g);
    s.push(ElementSpec::new("audiotestsrc").with_role(Role::AudioSource));
    s.caps("audio/x-raw,channels=2,rate=48000");
    s.push(audio_encoder(ctx, false));
    s.push(audio_parser(ctx));
    s.push(aqueue());
    s.join(mux);
}

pub(crate) fn push_overlay(ctx: &Ctx, s: &mut Seq) {
    if ctx.overlay {
        s.push(overlay());
        s.push(pqueue());
    }
}

// --- audio-only ------------------------------------------------------------

pub(crate) fn audio_only(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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
