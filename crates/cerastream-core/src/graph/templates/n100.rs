//! Intel N100 pipeline templates. QuickSync (`qsv*`) hardware decode/encode with
//! VA-API post-processing (`vapostproc` / `vajpegdec`). Moved verbatim from the
//! monolithic `builder.rs` (device-quality wave 2, todo 10) — a pure code move
//! behind the [`crate::graph::spec::PlatformProfile::N100`] dispatch arm.

use crate::graph::builder::{Ctx, Seq};
use crate::graph::spec::{ElementSpec, Framerate, GraphSpec, Resolution, Role};

use super::encoders::{platform_video_encoder, video_parser};
use super::{
    alsa_audio, aqueue, drop_identity, h264_caps, h265_caps, identity_named, jpeg_caps, pqueue,
    push_overlay, test_audio, vqueue,
};

fn n100_audio(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
    alsa_audio(
        ctx,
        g,
        mux,
        "hw:1",
        Some("audio/x-raw,rate=48000,channels=2"),
    );
}

pub(crate) fn n100_libuvc(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn n100_libuvc_h265(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn n100_v4l_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn n100_decklink(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn n100_rtmp(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn n100_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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
