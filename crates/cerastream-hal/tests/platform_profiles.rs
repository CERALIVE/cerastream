//! Per-platform expectation tests.
//!
//! Each test asserts the HAL's claimed encoder element, the bitrate-property
//! handle + unit (`venc_bps` ⇒ bits/s, `venc_kbps` ⇒ kbit/s), and at least
//! three platform-specific properties whose values are traced to a named golden
//! fixture (cited inline). No GStreamer element is instantiated — these are
//! pure string/property assertions against the profile data.

use cerastream_hal::{
    profile, BitrateUnit, Codec, Generic, HardwareKind, Jetson, PlatformProfile, Rk3588, N100,
};

#[test]
fn jetson_profile_matches_fixtures() {
    let p = Jetson;
    assert_eq!(p.h265_encoder().element, "nvv4l2h265enc");
    assert_eq!(p.h264_encoder().element, "nvv4l2h264enc");
    assert_eq!(p.h265_encoder().codec, Codec::H265);

    assert_eq!(p.h265_encoder().bitrate.element_name, "venc_bps");
    assert_eq!(p.h265_encoder().bitrate.unit, BitrateUnit::BitsPerSecond);
    // `nvv4l2h26xenc` expose the runtime bitrate as the GObject `bitrate` (bits/s).
    assert_eq!(p.h265_encoder().bitrate.gobject_property, "bitrate");
    assert_eq!(p.h264_encoder().bitrate.gobject_property, "bitrate");

    // Fixture: tests/fixtures/pipelines/jetson/h265_camlink_1080p
    //   nvv4l2h265enc control-rate=1 ... preset-level=4 maxperf-enable=true
    //   EnableTwopassCBR=true insert-sps-pps=true name=venc_bps
    let e = p.h265_encoder();
    assert!(e.has_property("control-rate", "1"));
    assert!(e.has_property("preset-level", "4"));
    assert!(e.has_property("maxperf-enable", "true"));
    assert!(e.has_property("EnableTwopassCBR", "true"));
    assert!(e.has_property("insert-sps-pps", "true"));

    assert_eq!(p.convert_chain(), &["nvvidconv"]);
    assert_eq!(p.source_caps_preference(), "video/x-raw(memory:NVMM)");
    assert!(p.capabilities().hardware_accelerated);
}

#[test]
fn rk3588_profile_matches_fixtures() {
    let p = Rk3588;
    assert_eq!(p.h265_encoder().element, "mpph265enc");
    assert_eq!(p.h264_encoder().element, "mpph264enc");

    assert_eq!(p.h265_encoder().bitrate.element_name, "venc_bps");
    assert_eq!(p.h265_encoder().bitrate.unit, BitrateUnit::BitsPerSecond);
    // RK3588's `mpph26xenc` expose the runtime bitrate as `bps`, NOT `bitrate` —
    // the confirmed production bug this whole change fixes. Instance name stays
    // `venc_bps`; only the GObject property differs from Jetson.
    assert_eq!(p.h265_encoder().bitrate.gobject_property, "bps");
    assert_eq!(p.h264_encoder().bitrate.gobject_property, "bps");

    // Fixture: tests/fixtures/pipelines/rk3588/h265_hdmi_1080p
    //   mpph265enc zero-copy-pkt=0 qp-max=51 gop=120 width=1920 height=1080 name=venc_bps
    let e = p.h265_encoder();
    assert!(e.has_property("zero-copy-pkt", "0"));
    assert!(e.has_property("qp-max", "51"));
    assert!(e.has_property("gop", "120"));
    assert!(e.has_property("width", "1920"));
    assert!(e.has_property("height", "1080"));

    assert_eq!(p.source_caps_preference(), "video/x-raw,format=NV12");
    assert!(p.capabilities().hardware_accelerated);
}

#[test]
fn n100_profile_matches_fixtures() {
    let p = N100;
    assert_eq!(p.h265_encoder().element, "qsvh265enc");
    assert_eq!(p.h264_encoder().element, "qsvh264enc");

    assert_eq!(p.h265_encoder().bitrate.element_name, "venc_kbps");
    assert_eq!(
        p.h265_encoder().bitrate.unit,
        BitrateUnit::KilobitsPerSecond
    );
    // `qsvh26xenc` expose the runtime bitrate as the GObject `bitrate` (kbit/s).
    assert_eq!(p.h265_encoder().bitrate.gobject_property, "bitrate");
    assert_eq!(p.h264_encoder().bitrate.gobject_property, "bitrate");

    // Fixture: tests/fixtures/pipelines/n100/h265_libuvc_h264_1080
    //   qsvh265enc gop-size=60 rate-control=1 target-usage=7 low-latency=true name=venc_kbps
    let e = p.h265_encoder();
    assert!(e.has_property("gop-size", "60"));
    assert!(e.has_property("rate-control", "1"));
    assert!(e.has_property("target-usage", "7"));
    assert!(e.has_property("low-latency", "true"));

    assert_eq!(p.convert_chain(), &["videoconvert"]);
    assert!(p.capabilities().hardware_accelerated);
}

#[test]
fn generic_profile_matches_fixtures() {
    let p = Generic;
    // Software path: x264enc is the only encoder present in the generic corpus;
    // x265enc is the claimed H.265 element (no generic H.265 fixture exists).
    assert_eq!(p.h264_encoder().element, "x264enc");
    assert_eq!(p.h265_encoder().element, "x265enc");

    assert_eq!(p.h264_encoder().bitrate.element_name, "venc_kbps");
    assert_eq!(
        p.h264_encoder().bitrate.unit,
        BitrateUnit::KilobitsPerSecond
    );
    // `x26xenc` expose the runtime bitrate as the GObject `bitrate` (kbit/s).
    assert_eq!(p.h264_encoder().bitrate.gobject_property, "bitrate");
    assert_eq!(p.h265_encoder().bitrate.gobject_property, "bitrate");

    // Three platform-specific properties — fixture:
    // tests/fixtures/pipelines/generic/x264_superfast_camlink
    //   x264enc speed-preset=2 key-int-max=60 name=venc_kbps ... videoconvert
    let e = p.h264_encoder();
    assert!(e.has_property("speed-preset", "2")); // (1)
    assert!(e.has_property("key-int-max", "60")); // (2)
    assert_eq!(p.convert_chain(), &["videoconvert"]); // (3) software convert chain

    assert!(!p.capabilities().hardware_accelerated);
}

#[test]
fn bitrate_unit_follows_venc_handle() {
    // venc_bps ⇒ bits/second (Jetson, RK3588)
    for kind in [HardwareKind::Jetson, HardwareKind::Rk3588] {
        let enc = profile(kind).default_encoder();
        assert_eq!(enc.bitrate.element_name, "venc_bps", "{kind:?}");
        assert_eq!(enc.bitrate.unit, BitrateUnit::BitsPerSecond, "{kind:?}");
    }
    // venc_kbps ⇒ kilobits/second (N100, generic)
    for kind in [HardwareKind::N100, HardwareKind::Generic] {
        let enc = profile(kind).default_encoder();
        assert_eq!(enc.bitrate.element_name, "venc_kbps", "{kind:?}");
        assert_eq!(enc.bitrate.unit, BitrateUnit::KilobitsPerSecond, "{kind:?}");
    }
}

#[test]
fn gobject_bitrate_property_matches_encoder_family() {
    // The real GObject property the bitrate loop writes — `bps` on RK3588's
    // `mpp*`, `bitrate` everywhere else. This is DISTINct from the `venc_bps`
    // instance name (both Jetson and RK3588 use `venc_bps`, yet only RK3588 uses
    // the `bps` property); a future platform that copies the wrong value would
    // silently no-op live bitrate control, so both codecs are pinned here.
    let expected: &[(HardwareKind, &str)] = &[
        (HardwareKind::Rk3588, "bps"),
        (HardwareKind::Jetson, "bitrate"),
        (HardwareKind::N100, "bitrate"),
        (HardwareKind::Generic, "bitrate"),
    ];
    for (kind, property) in expected {
        let p = profile(*kind);
        assert_eq!(
            p.h264_encoder().bitrate.gobject_property,
            *property,
            "{kind:?} h264"
        );
        assert_eq!(
            p.h265_encoder().bitrate.gobject_property,
            *property,
            "{kind:?} h265"
        );
    }
}

#[test]
fn jetson_bitrate_range_valid() {
    let p = Jetson;
    let range = p.bitrate_range();
    assert_eq!(range.unit, BitrateUnit::BitsPerSecond);
    assert_eq!(range.min, 500_000);
    assert_eq!(range.max, 20_000_000);
    assert!(range.min < range.max);
}

#[test]
fn rk3588_bitrate_range_valid() {
    let p = Rk3588;
    let range = p.bitrate_range();
    assert_eq!(range.unit, BitrateUnit::BitsPerSecond);
    assert_eq!(range.min, 500_000);
    assert_eq!(range.max, 20_000_000);
    assert!(range.min < range.max);
}

#[test]
fn n100_bitrate_range_valid() {
    let p = N100;
    let range = p.bitrate_range();
    assert_eq!(range.unit, BitrateUnit::KilobitsPerSecond);
    assert_eq!(range.min, 500);
    assert_eq!(range.max, 20_000);
    assert!(range.min < range.max);
}

#[test]
fn generic_bitrate_range_valid() {
    let p = Generic;
    let range = p.bitrate_range();
    assert_eq!(range.unit, BitrateUnit::KilobitsPerSecond);
    assert_eq!(range.min, 500);
    assert_eq!(range.max, 15_000);
    assert!(range.min < range.max);
}

#[test]
fn bitrate_range_unit_matches_encoder() {
    // Jetson and RK3588 use bits/second
    for kind in [HardwareKind::Jetson, HardwareKind::Rk3588] {
        let p = profile(kind);
        let range = p.bitrate_range();
        let enc = p.default_encoder();
        assert_eq!(range.unit, enc.bitrate.unit, "{kind:?}");
    }
    // N100 and Generic use kilobits/second
    for kind in [HardwareKind::N100, HardwareKind::Generic] {
        let p = profile(kind);
        let range = p.bitrate_range();
        let enc = p.default_encoder();
        assert_eq!(range.unit, enc.bitrate.unit, "{kind:?}");
    }
}
