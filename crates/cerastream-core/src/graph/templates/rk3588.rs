//! Rockchip RK3588 pipeline templates. Rockchip MPP (`mpp*`) hardware
//! decode/encode; the shipping SBC target. Moved verbatim from the monolithic
//! `builder.rs` (device-quality wave 2, todo 10) — a pure code move behind the
//! [`crate::graph::spec::PlatformProfile::Rk3588`] dispatch arm.
//!
//! The hardcoded capture device nodes and ALSA card strings here (`/dev/hdmirx`,
//! `hw:CARD=rockchiphdmiin`, `/dev/usb_capture`, `hw:5`, `hw:CARD=usbaudio`) are
//! the leakage sites todo 11 replaces with probe-driven values; this todo moves
//! them byte-for-byte.

use crate::graph::builder::{Ctx, Seq};
use crate::graph::spec::{ElementSpec, Framerate, GraphSpec, Resolution, Role};

use super::encoders::{platform_video_encoder, video_parser};
use super::{
    alsa_audio, drop_identity, framerate_caps, h264_caps, h265_caps, identity_named, jpeg_caps,
    pqueue, push_overlay, test_audio, vqueue,
};

fn rk_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize, device: &str) {
    alsa_audio(ctx, g, mux, device, None);
}

pub(crate) fn rk_hdmi(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn rk_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn rk_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn rk_usb_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn rk_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn rk_srt(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn rk_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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
