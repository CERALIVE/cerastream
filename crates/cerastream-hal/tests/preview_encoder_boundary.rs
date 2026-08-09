//! The hardware-preview boundary: which board gets a hardware preview encoder is
//! PROFILE DATA, never a platform conditional.
//!
//! The shipped N100 profile declares no preview-encoder capability — no QSV or
//! VA-API preview encoder exists yet and this change invents none. What the
//! fixture below proves is the property that matters for the day one is written:
//! granting an x86 board hardware preview is a profile-descriptor-only change.
//! `N100WithPreviewFixture` overrides `preview_encoder()` and NOTHING else, and
//! resolution succeeds for it immediately.
//!
//! The fixture is TEST-ONLY and must stay that way —
//! `shipped_profiles_declare_hardware_preview_on_rk3588_only` pins every shipped
//! profile, N100 included, at `None`.

use cerastream_hal::{
    preview_encoder_for, resolve_preview_encoder, BitrateUnit, Capabilities, Codec, EncoderSpec,
    HardwareKind, HeaderEmission, KeyframeIntervalUnit, PlatformProfile, PreviewBitrateProperty,
    PreviewCapsContract, PreviewDimensionSource, PreviewEncoderSpec, PreviewFramerateHandling,
    PreviewKeyframeContract, VideoSourceDescriptor, N100,
};

/// The fixture capability. Deliberately NOT a researched QSV contract: this
/// change ships no x86 preview encoder, and claiming one here would be the
/// overclaim the boundary exists to prevent. It is a well-formed descriptor
/// whose only job is to be *some* declared capability.
const FIXTURE: PreviewEncoderSpec = PreviewEncoderSpec {
    element: "qsvh264enc",
    codec: Codec::H264,
    bitrate: PreviewBitrateProperty {
        property: "bitrate",
        unit: BitrateUnit::KilobitsPerSecond,
        scale_divisor: 1000,
    },
    keyframe: PreviewKeyframeContract {
        interval_property: "gop-size",
        interval_unit: KeyframeIntervalUnit::Frames,
        headers: HeaderEmission::ParserRepeatsHeaders,
    },
    caps: PreviewCapsContract {
        input_format: "NV12",
        dimensions: PreviewDimensionSource::SinkCaps,
        framerate: PreviewFramerateHandling::InheritUpstream,
        dimension_alignment: 2,
    },
    static_properties: &[("low-latency", "true")],
};

/// N100's shipped profile plus a preview-encoder capability — that one method is
/// the ONLY difference. Every other profile value delegates to [`N100`] verbatim,
/// so a passing resolution test can only be explained by the profile datum.
struct N100WithPreviewFixture;

impl PlatformProfile for N100WithPreviewFixture {
    fn hardware(&self) -> HardwareKind {
        N100.hardware()
    }
    fn h265_encoder(&self) -> EncoderSpec {
        N100.h265_encoder()
    }
    fn h264_encoder(&self) -> EncoderSpec {
        N100.h264_encoder()
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        N100.convert_chain()
    }
    fn source_caps_preference(&self) -> &'static str {
        N100.source_caps_preference()
    }
    fn capabilities(&self) -> Capabilities {
        N100.capabilities()
    }
    fn supported_source_kinds(&self) -> &'static [VideoSourceDescriptor] {
        N100.supported_source_kinds()
    }
    fn preview_encoder(&self) -> Option<PreviewEncoderSpec> {
        Some(FIXTURE)
    }
}

/// THE boundary test. Grant the existing N100 profile a capability and
/// hardware-preview resolution works — no generic module edited, no platform
/// conditional anywhere. Remove the `preview_encoder` override above (the
/// failure drill) and this test goes red, which is what makes it evidence.
#[test]
fn n100_profile_granted_a_fixture_capability_resolves_hardware_preview() {
    let resolved = resolve_preview_encoder(&N100WithPreviewFixture)
        .expect("a profile that declares a preview encoder must resolve one");

    assert_eq!(resolved.element, FIXTURE.element);
    assert_eq!(resolved.codec, Codec::H264);
    assert_eq!(resolved.bitrate, FIXTURE.bitrate);
    assert_eq!(resolved.keyframe, FIXTURE.keyframe);
    assert_eq!(resolved.caps, FIXTURE.caps);
}

/// The other half of the same claim: the fixture changed the CAPABILITY and
/// nothing else. If enabling hardware preview required touching any other
/// profile datum, "profile-descriptor-only" would be false.
#[test]
fn the_fixture_changes_the_capability_and_no_other_profile_datum() {
    let fixture = N100WithPreviewFixture;
    assert_eq!(fixture.hardware(), N100.hardware());
    assert_eq!(fixture.h264_encoder(), N100.h264_encoder());
    assert_eq!(fixture.h265_encoder(), N100.h265_encoder());
    assert_eq!(fixture.convert_chain(), N100.convert_chain());
    assert_eq!(
        fixture.source_caps_preference(),
        N100.source_caps_preference()
    );
    assert_eq!(fixture.capabilities(), N100.capabilities());
    assert_eq!(
        fixture.supported_source_kinds().len(),
        N100.supported_source_kinds().len()
    );
    assert!(
        N100.preview_encoder().is_none(),
        "the fixture must not leak into the shipped N100 profile"
    );
}

/// RK3588 is the only board with a second encode session cleared for preview
/// today. Every other shipped profile — N100 included — declares none, and a new
/// platform inherits `None` from the trait default rather than silently claiming
/// a hardware preview it has never run.
#[test]
fn shipped_profiles_declare_hardware_preview_on_rk3588_only() {
    for kind in [
        HardwareKind::Jetson,
        HardwareKind::N100,
        HardwareKind::Generic,
    ] {
        assert!(
            preview_encoder_for(kind).is_none(),
            "{kind:?} must declare no preview-encoder capability"
        );
    }
    assert!(
        preview_encoder_for(HardwareKind::Rk3588).is_some(),
        "RK3588 must declare its preview-encoder capability"
    );
}

/// The RK3588 capability's full property contract, `rc-mode=cbr` first.
///
/// The rate-control mode is ours to pin, not the plugin's to choose (#112): the
/// production H.264 template pins it explicitly, so the preview descriptor states
/// it explicitly too and never inherits whatever `gstreamer1.0-rockchip1` happens
/// to default to after the image pipeline's next bump.
#[test]
fn rk3588_preview_capability_states_its_whole_contract() {
    let spec =
        preview_encoder_for(HardwareKind::Rk3588).expect("RK3588 declares a preview encoder");

    assert_eq!(spec.element, "mpph264enc");
    assert_eq!(spec.codec, Codec::H264);
    assert!(
        spec.has_property("rc-mode", "cbr"),
        "the preview descriptor must PIN rate control, never inherit the plugin default"
    );

    // `mpp*` expose runtime rate control as `bps` in bits/second — not `bitrate`,
    // and not kilobits. Writing the wrong name silently no-ops preview rate
    // control; the wrong scale feeds it a 1000x-off value.
    assert_eq!(spec.bitrate.property, "bps");
    assert_eq!(spec.bitrate.unit, BitrateUnit::BitsPerSecond);
    assert_eq!(spec.bitrate.scale_divisor, 1);
    assert_eq!(spec.bitrate.value_for(1_500_000), 1_500_000);

    assert_eq!(spec.keyframe.interval_property, "gop");
    assert_eq!(spec.keyframe.interval_unit, KeyframeIntervalUnit::Frames);
    assert_eq!(spec.keyframe.headers, HeaderEmission::ParserRepeatsHeaders);

    // The preview branch downscales upstream (`videoscale` + capsfilter), so the
    // encoder reads its dimensions off the sink caps rather than the in-encoder
    // `width`/`height` the program path uses.
    assert_eq!(spec.caps.input_format, "NV12");
    assert_eq!(spec.caps.dimensions, PreviewDimensionSource::SinkCaps);
    assert_eq!(
        spec.caps.framerate,
        PreviewFramerateHandling::InheritUpstream
    );
    assert_eq!(640 % spec.caps.dimension_alignment, 0);
    assert_eq!(360 % spec.caps.dimension_alignment, 0);
}

/// Contract well-formedness, applied to every capability any profile declares —
/// a fifth platform added per `docs/adding-a-platform.md` gets this for free.
#[test]
fn every_declared_capability_is_well_formed() {
    for kind in [
        HardwareKind::Jetson,
        HardwareKind::Rk3588,
        HardwareKind::N100,
        HardwareKind::Generic,
    ] {
        let Some(spec) = preview_encoder_for(kind) else {
            continue;
        };
        assert!(!spec.element.is_empty(), "{kind:?}: element must be named");
        assert!(
            !spec.bitrate.property.is_empty(),
            "{kind:?}: bitrate property must be named"
        );
        // Scale and unit must agree, or the preview bitrate write is off by 1000x.
        let expected_scale = match spec.bitrate.unit {
            BitrateUnit::BitsPerSecond => 1,
            BitrateUnit::KilobitsPerSecond => 1000,
        };
        assert_eq!(
            spec.bitrate.scale_divisor, expected_scale,
            "{kind:?}: bitrate scale/unit mismatch"
        );
        assert!(
            !spec.keyframe.interval_property.is_empty(),
            "{kind:?}: keyframe interval property must be named"
        );
        assert!(
            spec.caps.dimension_alignment > 0,
            "{kind:?}: dimension alignment must be positive"
        );
        let mut keys: Vec<&str> = spec.static_properties.iter().map(|(k, _)| *k).collect();
        assert!(
            keys.iter().all(|k| !k.is_empty()),
            "{kind:?}: empty static-property key"
        );
        keys.sort_unstable();
        let before = keys.len();
        keys.dedup();
        assert_eq!(
            before,
            keys.len(),
            "{kind:?}: duplicate static properties silently override at realization"
        );
    }
}
