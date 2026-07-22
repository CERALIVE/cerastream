//! NVIDIA Jetson pipeline templates. NVMM-memory decode/scale via `nvvidconv`
//! with the `nvv4l2*` hardware codecs (H.264/H.265) and an `x264enc`
//! force-software fallback. Moved verbatim from the monolithic `builder.rs`
//! (device-quality wave 2, todo 10) — a pure code move behind the
//! [`crate::graph::spec::PlatformProfile::Jetson`] dispatch arm.

use crate::graph::builder::{Ctx, Seq};
use crate::graph::spec::{ElementSpec, Framerate, GraphSpec, Resolution, Role, VideoCodec};

use super::encoders::{platform_video_encoder, video_parser, x264enc};
use super::{
    alsa_audio, aqueue, drop_identity, framerate_caps, h264_caps, h264parse, h265_caps,
    identity_named, jpeg_caps, nvvidconv_im, pqueue, push_overlay, raw_dims_caps, test_audio,
    vqueue,
};

fn jetson_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    alsa_audio(ctx, g, mux, "hw:2", None);
}

pub(crate) fn jetson_camlink(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn jetson_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn jetson_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn jetson_v4l_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn jetson_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn jetson_srt(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn jetson_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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
