//! The staged layer model must preserve the existing platform contracts.

use cerastream_hal::platform::{
    board_from_compatible, chain_for, resolve, BoardId, ElementDecl, Provider, Resolution, Slot,
};
use cerastream_hal::{
    preference_hint, profile, CaptureNormalization, Codec, DecoderCodec, HardwareKind,
};

const KINDS: [HardwareKind; 4] = [
    HardwareKind::Generic,
    HardwareKind::Jetson,
    HardwareKind::N100,
    HardwareKind::Rk3588,
];
const BOARDS: [Option<BoardId>; 2] = [None, Some(BoardId::OrangePi5Plus)];
const SLOTS: [Slot; 9] = [
    Slot::Decode(DecoderCodec::H264),
    Slot::Decode(DecoderCodec::H265),
    Slot::Decode(DecoderCodec::Mjpeg),
    Slot::Normalize,
    Slot::Compose,
    Slot::Encode(Codec::H264),
    Slot::Encode(Codec::H265),
    Slot::PreviewEncode,
    Slot::NetworkDecode,
];

fn element(
    factory: &'static str,
    static_props: &'static [(&'static str, &'static str)],
    bitrate: Option<cerastream_hal::BitrateProperty>,
    input_formats: &'static [&'static str],
    needs_scaler: bool,
) -> Provider {
    Provider::Element(ElementDecl {
        factory,
        static_props,
        bitrate,
        input_formats,
        needs_scaler,
    })
}

fn expected(kind: HardwareKind, slot: Slot) -> Option<Provider> {
    let profile = profile(kind);
    match slot {
        Slot::Decode(codec) => Some(Provider::Detected {
            hint: preference_hint(codec, kind),
        }),
        Slot::Encode(Codec::H265) if kind == HardwareKind::Generic => None,
        Slot::Encode(codec) => {
            let spec = match codec {
                Codec::H264 => profile.h264_encoder(),
                Codec::H265 => profile.h265_encoder(),
            };
            Some(element(
                spec.element,
                spec.static_properties,
                Some(spec.bitrate),
                spec.input_formats,
                false,
            ))
        }
        Slot::Normalize => {
            let normalization = profile.capture_normalization();
            let factory = match normalization {
                CaptureNormalization::Software { element, .. }
                | CaptureNormalization::Rga { element, .. } => element,
            };
            Some(element(
                factory,
                normalization.converter_properties(),
                None,
                &[],
                factory == "videoconvert",
            ))
        }
        Slot::Compose => match kind {
            HardwareKind::Rk3588 => Some(element("rgacompositor", &[], None, &[], false)),
            HardwareKind::Generic | HardwareKind::N100 | HardwareKind::Jetson => None,
        },
        Slot::PreviewEncode => profile.preview_encoder().map(|spec| {
            assert_eq!(spec.caps.input_format, "NV12");
            element(
                spec.element,
                spec.static_properties,
                Some(cerastream_hal::BitrateProperty {
                    element_name: "preview_enc",
                    gobject_property: spec.bitrate.property,
                    unit: spec.bitrate.unit,
                }),
                &["NV12"],
                false,
            )
        }),
        Slot::NetworkDecode => Some(match kind {
            HardwareKind::Rk3588 => element("tsdemux", &[], None, &[], false),
            HardwareKind::Generic | HardwareKind::N100 | HardwareKind::Jetson => Provider::Autoplug,
        }),
    }
}

#[test]
fn chain_equivalence_preserves_every_existing_slot_with_and_without_a_board() {
    for kind in KINDS {
        for board in BOARDS {
            let chain = chain_for(kind, board);
            for slot in SLOTS {
                let actual = resolve(chain, slot);
                match (actual, expected(kind, slot)) {
                    (Resolution::Selected { provider, .. }, Some(expected)) => {
                        assert_eq!(*provider, expected, "{kind:?}/{board:?}/{slot:?}");
                    }
                    (Resolution::Unsupported { slot: refused, .. }, None) => {
                        assert_eq!(refused, slot, "{kind:?}/{board:?}/{slot:?}");
                    }
                    (actual, expected) => {
                        panic!("{kind:?}/{board:?}/{slot:?}: {actual:?} != {expected:?}");
                    }
                }
            }
            let default_codec = chain
                .specific
                .iter()
                .chain(chain.general)
                .find_map(|layer| layer.default_codec);
            assert_eq!(default_codec, Some(profile(kind).default_encoder().codec));
        }
    }
}

#[test]
fn rk3588_is_sealed_with_and_without_the_board() {
    for board in BOARDS {
        assert!(chain_for(HardwareKind::Rk3588, board).sealed, "{board:?}");
    }
}

#[test]
fn chains_keep_the_declared_layer_order_and_board_scope() {
    for (kind, specific, general) in [
        (
            HardwareKind::Rk3588,
            &["rk3588", "rockchip_mpp"][..],
            &["arm64", "generic"][..],
        ),
        (
            HardwareKind::N100,
            &["n100", "intel_qsv"][..],
            &["amd64", "generic"][..],
        ),
        (
            HardwareKind::Jetson,
            &["jetson", "nvidia_nvmm"][..],
            &["arm64", "generic"][..],
        ),
        (HardwareKind::Generic, &[][..], &["generic"][..]),
    ] {
        for board in BOARDS {
            let chain = chain_for(kind, board);
            assert_eq!(
                chain
                    .specific
                    .iter()
                    .map(|layer| layer.id)
                    .collect::<Vec<_>>(),
                specific
            );
            assert_eq!(
                chain
                    .general
                    .iter()
                    .map(|layer| layer.id)
                    .collect::<Vec<_>>(),
                general
            );
            assert_eq!(chain.sealed, kind == HardwareKind::Rk3588);
            assert_eq!(
                chain.board.map(|layer| layer.id),
                (kind == HardwareKind::Rk3588 && board.is_some()).then_some("opi5plus")
            );
            assert!(chain.board.is_none_or(|layer| layer.quirks.is_empty()));
        }
    }
}

#[test]
fn board_identity_matches_only_the_exact_nul_separated_token() {
    for ids in [
        "xunlong,orangepi-5-plus",
        "xunlong,orangepi-5-plus\0rockchip,rk3588",
        "rockchip,rk3588\0xunlong,orangepi-5-plus\0",
    ] {
        assert_eq!(
            board_from_compatible(ids),
            Some(BoardId::OrangePi5Plus),
            "{ids:?}"
        );
    }
    for ids in [
        "",
        "radxa,rock-5b-plus\0rockchip,rk3588",
        "xunlong,orangepi-5",
        "xunlong,orangepi-5-plus-extra",
        "prefix-xunlong,orangepi-5-plus",
        "xunlong,orangepi-5-plus\n",
        "XUNLONG,ORANGEPI-5-PLUS",
    ] {
        assert_eq!(board_from_compatible(ids), None, "{ids:?}");
    }
}
