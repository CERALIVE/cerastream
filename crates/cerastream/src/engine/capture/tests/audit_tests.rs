use cerastream_core::sources::InputKind;
use cerastream_hal::{DecoderClass, DetectedDecoder, HardwareKind};
use cerastream_ipc::error::CaptureCause;

use super::super::{
    converter_preflight, platform_plan::PlatformPlan, probe::resolve_leg_decoder_from,
};
use super::{build_capture_leg_spec_with, build_capture_leg_spec_with_probes, CaptureLegSpecError};

const OUTPUT_CAPS: &str = "video/x-raw,format=NV12,width=1920,height=1080,framerate=30/1";

fn general_only_mjpeg() -> (InputKind, [DetectedDecoder; 1]) {
    (
        InputKind::Mjpeg {
            device: Some("/dev/unopened-audit-fixture".into()),
            resolution: None,
            framerate: None,
        },
        [DetectedDecoder::new("jpegdec", DecoderClass::Software, 256)],
    )
}

#[test]
fn sealed_capture_refuses_a_general_only_decoder_with_typed_unavailability() {
    let (source, detected) = general_only_mjpeg();

    let rejected = build_capture_leg_spec_with_probes(
        &source,
        OUTPUT_CAPS,
        PlatformPlan::new(HardwareKind::Rk3588),
        true,
        &detected,
    );

    assert!(
        matches!(
            rejected,
            Err(CaptureLegSpecError::Unavailable(
                CaptureCause::DecoderUnavailable
            ))
        ),
        "sealed capture must refuse an absent MPP decoder: {rejected:?}"
    );
    let allowed = build_capture_leg_spec_with_probes(
        &source,
        OUTPUT_CAPS,
        PlatformPlan::new(HardwareKind::Generic),
        true,
        &detected,
    )
    .expect("unsealed capture can select the available general decoder");
    assert!(allowed.factories().contains_key("jpegdec"));
}

#[test]
fn sealed_capture_audit_rejects_a_decoder_selected_from_general_layers() {
    let (source, detected) = general_only_mjpeg();
    // The final audit must catch a general decoder even if an earlier chooser lets it through.
    let build = |platform| {
        build_capture_leg_spec_with(
            PlatformPlan::new(platform),
            &source,
            None,
            OUTPUT_CAPS,
            |normalization| converter_preflight::resolve_from_probe(normalization, true),
            |kind, _| resolve_leg_decoder_from(kind, HardwareKind::Generic, &detected),
        )
    };

    let rejected = build(HardwareKind::Rk3588);

    assert!(
        matches!(
            rejected,
            Err(CaptureLegSpecError::Unavailable(
                CaptureCause::SoftwarePixelPathRejected
            ))
        ),
        "sealed capture must audit the actual selected decoder: {rejected:?}"
    );
    let allowed = build(HardwareKind::Generic)
        .expect("the same general decoder is allowed on an unsealed chain");
    assert!(allowed.factories().contains_key("jpegdec"));
}
