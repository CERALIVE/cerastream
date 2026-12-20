//! Island shapes: declared MPP decoders and one DMA-BUF normalization path.

use crate::graph::builder::{Ctx, Seq};
use crate::graph::spec::{ElementSpec, Framerate, GraphSpec, Resolution, Role};

use super::encoders::{platform_video_encoder, video_parser};
use super::{
    aac_decoder, alsa_audio, drop_identity, h264_caps, h265_caps, identity_named, jpeg_caps,
    pqueue, push_overlay, test_audio, vqueue,
};

fn normalize(s: &mut Seq) {
    use crate::graph::normalization::{pixel_aspect, scaler};
    s.push(scaler("rgaconvert"));
    let par = pixel_aspect(true);
    s.caps(&format!("video/x-raw(memory:DMABuf),format=NV12{par}"));
}

fn encode(ctx: &Ctx, s: &mut Seq, with_dims: bool) {
    normalize(s);
    push_overlay(ctx, s);
    s.push(platform_video_encoder(ctx, with_dims));
    s.push(video_parser(ctx));
}

pub(crate) fn rk_hdmi(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let mut s = Seq::new(g);
    s.push(
        ElementSpec::new("v4l2src")
            .prop("device", ctx.video_device_str())
            .prop("io-mode", "dmabuf")
            .with_role(Role::VideoSource),
    );
    s.push(identity_named("ptsfixup", Role::PtsFixup));
    s.push(drop_identity());
    s.push(identity_named("v_delay", Role::VideoDelay));
    s.framerate(ctx.fps);
    encode(ctx, &mut s, true);
    s.push(vqueue());
    s.join(mux);
    alsa_audio(ctx, g, mux, None);
}

fn uvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize, caps: Option<String>, parser: &str) {
    let mut s = Seq::new(g);
    s.push(
        ElementSpec::new("libuvch264src")
            .prop("index", "0")
            .with_role(Role::VideoSource),
    );
    if let Some(caps) = caps {
        s.caps(&caps);
    }
    s.push(vqueue());
    s.push(ElementSpec::new(parser));
    s.push(ElementSpec::new("mppvideodec"));
    s.push(identity_named("v_delay", Role::VideoDelay));
    encode(ctx, &mut s, false);
    s.push(vqueue());
    s.join(mux);
    alsa_audio(ctx, g, mux, None);
}

pub(crate) fn rk_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    uvc(ctx, g, mux, h264_caps(ctx.res, ctx.fps, false), "h264parse");
}

pub(crate) fn rk_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    uvc(ctx, g, mux, h265_caps(ctx.res, ctx.fps), "h265parse");
}

pub(crate) fn rk_usb_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let mut s = Seq::new(g);
    s.push(
        ElementSpec::new("v4l2src")
            .prop("device", ctx.video_device_str())
            .prop("io-mode", "dmabuf")
            .with_role(Role::VideoSource),
    );
    s.caps(&jpeg_caps(ctx.res, ctx.fps));
    s.push(identity_named("v_delay", Role::VideoDelay));
    s.push(ElementSpec::new("mppjpegdec"));
    encode(ctx, &mut s, false);
    s.push(vqueue());
    s.join(mux);
    alsa_audio(ctx, g, mux, None);
}

fn network(ctx: &Ctx, g: &mut GraphSpec, mux: usize, source: ElementSpec, demuxer: &str) {
    let src = g.push(source.with_role(Role::VideoSource));
    let demux = g.push(ElementSpec::new(demuxer).named("demux", Role::Demux));
    g.link(src, demux);
    let mut s = Seq::new(g);
    s.branch(demux, (demuxer == "flvdemux").then_some("video"));
    s.push(vqueue());
    s.push(identity_named("v_delay", Role::VideoDelay));
    if demuxer == "flvdemux" {
        s.push(ElementSpec::new("h264parse"));
    }
    // mppvideodec accepts both elementary codecs; demux caps select the codec.
    s.push(ElementSpec::new("mppvideodec"));
    s.push(ElementSpec::new("videorate"));
    s.caps(&format!(
        "video/x-raw,framerate={},format=NV12",
        ctx.fps.unwrap_or(Framerate::F30).fraction()
    ));
    encode(ctx, &mut s, false);
    s.join(mux);

    s.branch(demux, (demuxer == "flvdemux").then_some("audio"));
    s.push(vqueue());
    s.push(ElementSpec::new("aacparse"));
    s.push(aac_decoder());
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

pub(crate) fn rk_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    network(
        ctx,
        g,
        mux,
        ElementSpec::new("rtmpsrc").prop("location", "rtmp://127.0.0.1/publish/live"),
        "flvdemux",
    );
}

pub(crate) fn rk_srt(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    network(
        ctx,
        g,
        mux,
        ElementSpec::new("udpsrc")
            .prop("uri", "udp://127.0.0.1:4001")
            .prop("buffer-size", "8388608"),
        "tsdemux",
    );
}

pub(crate) fn rk_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    let (w, h) = ctx.res.unwrap_or(Resolution::P1080).dims();
    let fps = ctx.fps.unwrap_or(Framerate::F30).fraction();
    let mut s = Seq::new(g);
    s.push(ElementSpec::new("videotestsrc").with_role(Role::VideoSource));
    s.caps(&format!(
        "video/x-raw,width={w},height={h},framerate={fps},format=NV12"
    ));
    s.push(pqueue());
    encode(ctx, &mut s, false);
    s.push(vqueue());
    s.join(mux);
    test_audio(ctx, g, mux);
}
