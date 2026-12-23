//! The per-platform hardware/software video encoder element factories and the
//! `(platform, codec)` dispatch that selects between them. Moved verbatim from
//! the monolithic `builder.rs` (device-quality wave 2, todo 10) — the emitted
//! rate-control tuning is faithful realization, not part of the equivalence
//! relation (see [`crate::graph::signature`]).

use crate::graph::builder::Ctx;
use crate::graph::spec::{ElementSpec, PlatformProfile, Resolution, Role, SourceKind, VideoCodec};

pub(crate) fn x264enc(ctx: &Ctx) -> ElementSpec {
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

/// RK3588 hardware H.265 encoder. `rc-mode=cbr` is pinned, not inherited: it is
/// the `gstreamer1.0-rockchip1` default today, so pinning costs nothing, but that
/// default belongs to a plugin package the image pipeline bumps independently.
///
/// No `bps-max`/`bps-min` is emitted, deliberately — on the shipping stack
/// (`gstreamer1.0-rockchip1 1.14-4`, `librockchip-mpp1 1.5.0-1`) they are inert as
/// rate bounds: a `bps-max` 5x BELOW the target leaves the bitstream byte-identical,
/// while `bps-max=1` breaks encoder init into a 0-byte stream. The only effective
/// lever is `bps`, written every 20ms by `engine::encode::set_encoder_bitrate`.
fn mpph265(ctx: &Ctx, with_dims: bool) -> ElementSpec {
    let mut e = ElementSpec::new("mpph265enc")
        .prop("zero-copy-pkt", "0")
        .prop("rc-mode", "cbr")
        // After renegotiation the parser may have no parameter sets to repeat.
        .prop("header-mode", "each-idr")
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
/// `with_dims=false`, matching the `mpph265` structure. `rc-mode` is pinned and
/// `bps-max` omitted for the reasons documented on [`mpph265`].
fn mpph264(ctx: &Ctx, with_dims: bool) -> ElementSpec {
    let mut e = ElementSpec::new("mpph264enc")
        .prop("zero-copy-pkt", "0")
        .prop("rc-mode", "cbr")
        .prop("header-mode", "each-idr")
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
///   `mpph265enc` (RK3588); Generic + H265 is rejected upfront in [`crate::graph::builder::build`].
///
/// `with_dims=true` requests hardware scaling inside the RK3588 `mpp*`
/// encoders (used by `rk_hdmi`). It is a no-op on every other platform.
pub(crate) fn platform_video_encoder(ctx: &Ctx, with_dims: bool) -> ElementSpec {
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
pub(crate) fn video_parser(ctx: &Ctx) -> ElementSpec {
    ElementSpec::new(ctx.video.info().parser_factory).prop("config-interval", "-1")
}
