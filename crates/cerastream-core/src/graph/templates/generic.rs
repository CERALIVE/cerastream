//! Generic (software, no hardware acceleration) pipeline templates. Every leg
//! force-decodes to raw and encodes with `x264enc`; the audio leg uses the libav
//! `avenc_aac` software path. Moved verbatim from the monolithic `builder.rs`
//! (device-quality wave 2, todo 10) — a pure code move behind the
//! [`crate::graph::spec::PlatformProfile::Generic`] dispatch arm.

use crate::graph::builder::{Ctx, Seq};
use crate::graph::spec::{ElementSpec, Framerate, GraphSpec, Resolution, Role};
use crate::sources::spec::audio_capture_source;

use super::encoders::x264enc;
use super::{
    aqueue, audio_encoder, audio_parser, h264parse, identity_named, jpeg_caps, pqueue,
    push_overlay, test_audio, vqueue,
};

pub(crate) fn generic_camlink(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn generic_v4l_mjpeg(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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

pub(crate) fn generic_test(ctx: &Ctx, g: &mut GraphSpec, mux: usize) {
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
    let mut s = Seq::new(g);
    s.push(audio_capture_source(
        ctx.audio_backend,
        ctx.audio_device_str(),
    ));
    s.push(identity_named("a_delay", Role::AudioDelay));
    s.push(ElementSpec::new("volume").prop("volume", "1.0"));
    s.push(ElementSpec::new("audioconvert"));
    s.push(audio_encoder(ctx, true));
    s.push(audio_parser(ctx));
    s.push(aqueue());
    s.join(mux);
}
