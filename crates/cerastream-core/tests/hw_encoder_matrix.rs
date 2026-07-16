//! The 4 × 2 (platform × codec) encoder-matrix contract: for every requested
//! codec on every supported platform, the graph builder must place the encoder
//! element that matches HAL's [`EncoderSpec::element`] (the single canonical
//! table `spec::video_encoder_factory`). A drift here would mean CeraUI asking
//! for `codec:"h264"` on RK3588 and getting `x264enc` (software fallback)
//! instead of the hardware `mpph264enc` HAL claims — a silent regression the
//! golden fixture corpus cannot catch (it locks the H.265 path only).
//!
//! The HAL side of the same contract lives in `cerastream-hal`'s
//! `encoder_factories_match_core_video_encoder_factory_helper` — that test
//! iterates the four `PlatformProfile` implementations and asserts each
//! `h264_encoder()` / `h265_encoder()` element equals the very
//! `video_encoder_factory` result asserted here.

use cerastream_core::graph::{
    self, video_encoder_factory, AudioCodec, EncodeSpec, GraphError, GraphSpec, Overrides,
    PlatformProfile, Role, SourceKind, VideoCodec,
};

const PLATFORMS: [PlatformProfile; 4] = [
    PlatformProfile::Generic,
    PlatformProfile::Jetson,
    PlatformProfile::N100,
    PlatformProfile::Rk3588,
];

const HW_CODECS: [VideoCodec; 2] = [VideoCodec::H264, VideoCodec::H265];

fn build_test_pattern(
    platform: PlatformProfile,
    codec: VideoCodec,
) -> Result<GraphSpec, GraphError> {
    graph::build(
        platform,
        SourceKind::TestPattern,
        EncodeSpec::new(codec, AudioCodec::Aac),
        &Overrides::default(),
    )
}

#[test]
fn video_encoder_factory_table_matches_expected_matrix() {
    // Encodes the whole 4×3 dispatch matrix as a triple `(platform, codec,
    // expected)`. `None` marks a deliberate typed-unsupported cell; `Some(&str)`
    // pins the exact GStreamer element name (verified by the HAL lockstep
    // test to also equal each `PlatformProfile::{h264,h265}_encoder().element`).
    let expected: &[(PlatformProfile, VideoCodec, Option<&str>)] = &[
        // Force-software H.264 — every platform routes X264 to `x264enc`.
        (PlatformProfile::Generic, VideoCodec::X264, Some("x264enc")),
        (PlatformProfile::Jetson, VideoCodec::X264, Some("x264enc")),
        (PlatformProfile::N100, VideoCodec::X264, Some("x264enc")),
        (PlatformProfile::Rk3588, VideoCodec::X264, Some("x264enc")),
        // Platform-preferred H.264 (hw on Jetson/N100/RK3588, sw on Generic).
        (PlatformProfile::Generic, VideoCodec::H264, Some("x264enc")),
        (
            PlatformProfile::Jetson,
            VideoCodec::H264,
            Some("nvv4l2h264enc"),
        ),
        (PlatformProfile::N100, VideoCodec::H264, Some("qsvh264enc")),
        (
            PlatformProfile::Rk3588,
            VideoCodec::H264,
            Some("mpph264enc"),
        ),
        // Platform-preferred H.265 (Generic deliberately typed-unsupported —
        // no golden fixture pins `x265enc`, so surfacing `UnsupportedSource`
        // is safer than emitting an untested pipeline).
        (PlatformProfile::Generic, VideoCodec::H265, None),
        (
            PlatformProfile::Jetson,
            VideoCodec::H265,
            Some("nvv4l2h265enc"),
        ),
        (PlatformProfile::N100, VideoCodec::H265, Some("qsvh265enc")),
        (
            PlatformProfile::Rk3588,
            VideoCodec::H265,
            Some("mpph265enc"),
        ),
    ];
    for (platform, codec, want) in expected {
        assert_eq!(
            video_encoder_factory(*platform, *codec),
            *want,
            "video_encoder_factory({platform:?}, {codec:?}) mismatch"
        );
    }
}

#[test]
fn builder_realizes_hal_encoder_element_for_every_hw_platform_codec_combo() {
    // The 8 (platform × {H264, H265}) combos: for each, the builder MUST
    // place an element whose `factory` equals the lookup-table entry. This is
    // the load-bearing contract Todo 39 introduced — CeraUI wire codec →
    // realized encoder factory.
    for platform in PLATFORMS {
        for codec in HW_CODECS {
            let expected = video_encoder_factory(platform, codec);
            let built = build_test_pattern(platform, codec);
            match (expected, built) {
                (Some(want), Ok(spec)) => {
                    let idx = spec.role_index(Role::Encoder).unwrap_or_else(|| {
                        panic!(
                            "{platform:?}/{codec:?}: graph carries no Role::Encoder — the \
                             `venc_bps`/`venc_kbps` handle is load-bearing for the bitrate loop"
                        )
                    });
                    let element = &spec.elements[idx];
                    assert_eq!(
                        element.factory, want,
                        "{platform:?}/{codec:?}: builder emitted `{}`, expected `{}`",
                        element.factory, want
                    );
                }
                (None, Err(GraphError::UnsupportedSource { platform: p, kind })) => {
                    // Generic + H265 is the ONE typed-unsupported cell — cover
                    // it explicitly so a future accidental fallback (returning
                    // Ok with x265enc) fails loudly here.
                    assert_eq!(p, platform);
                    assert_eq!(kind, SourceKind::TestPattern);
                }
                (Some(want), Err(e)) => panic!(
                    "{platform:?}/{codec:?}: builder rejected the request with {e:?}; expected \
                     the graph to carry `{want}`"
                ),
                (None, Ok(spec)) => {
                    let idx = spec.role_index(Role::Encoder);
                    panic!(
                        "{platform:?}/{codec:?}: builder should have returned UnsupportedSource; \
                         instead produced a graph with encoder-role index {idx:?}"
                    )
                }
                (None, Err(e)) => {
                    panic!("{platform:?}/{codec:?}: expected UnsupportedSource, got {e:?}")
                }
            }
        }
    }
}

#[test]
fn rk3588_encoder_carries_venc_bps_handle_for_the_bps_property() {
    // The RK3588 encoder the builder places is the `mpp*` family whose runtime
    // bitrate lives on the GObject `bps` property (NOT `bitrate`) — the exact
    // mismatch the HAL `BitrateProperty.gobject_property` field encodes. Core has
    // no `cerastream-hal` dep, so this locks only the graph half: the encoder
    // factory is `mpph26xenc` and the bitrate-loop lookup handle is `venc_bps`.
    // The `gobject_property == "bps"` assertion lives in `cerastream-hal`'s
    // `platform_profiles`/`profile_conformance` tests and the engine's
    // `encoder_bitrate_property` test.
    for (codec, factory) in [
        (VideoCodec::H264, "mpph264enc"),
        (VideoCodec::H265, "mpph265enc"),
    ] {
        let spec =
            build_test_pattern(PlatformProfile::Rk3588, codec).expect("rk3588 encode builds");
        let idx = spec
            .role_index(Role::Encoder)
            .expect("rk3588 graph carries an encoder");
        let element = &spec.elements[idx];
        assert_eq!(element.factory, factory, "rk3588 {codec:?} encoder factory");
        assert_eq!(
            element.name.as_deref(),
            Some("venc_bps"),
            "rk3588 {codec:?} bitrate-loop lookup handle"
        );
    }
}

#[test]
fn generic_h265_is_typed_unsupported_on_every_source() {
    // Generic + H265 must be rejected regardless of source — the typed error
    // is what CeraUI reports back so the user knows the hardware requirement.
    // Uses the three sources Generic actually supports, so an accidental
    // fallthrough would still trip the assertion.
    for source in [
        SourceKind::TestPattern,
        SourceKind::Camlink,
        SourceKind::V4lMjpeg,
    ] {
        let built = graph::build(
            PlatformProfile::Generic,
            source,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
        );
        match built {
            Err(GraphError::UnsupportedSource { platform, kind }) => {
                assert_eq!(platform, PlatformProfile::Generic);
                assert_eq!(kind, source);
            }
            other => {
                panic!("Generic + H265 + {source:?}: expected UnsupportedSource, got {other:?}",)
            }
        }
    }
}

#[test]
fn h264_and_h265_use_matching_parsers() {
    // The encoder helper `platform_video_encoder` is paired with `video_parser`;
    // verify the pairing survives — a naked `h265parse` after an `nvv4l2h264enc`
    // (or vice versa) would break the mux ingest even if the encoder is right.
    for platform in [
        PlatformProfile::Jetson,
        PlatformProfile::N100,
        PlatformProfile::Rk3588,
    ] {
        let h264 = build_test_pattern(platform, VideoCodec::H264).unwrap();
        assert!(
            h264.factories().contains_key("h264parse"),
            "{platform:?} H264 graph must carry h264parse"
        );
        assert!(
            !h264.factories().contains_key("h265parse"),
            "{platform:?} H264 graph must NOT carry h265parse"
        );
        let h265 = build_test_pattern(platform, VideoCodec::H265).unwrap();
        assert!(
            h265.factories().contains_key("h265parse"),
            "{platform:?} H265 graph must carry h265parse"
        );
    }
}
