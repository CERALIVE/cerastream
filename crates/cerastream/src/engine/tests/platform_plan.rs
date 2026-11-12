use cerastream_core::config::Config;
use cerastream_core::sources::InputKind;
use cerastream_hal::platform::{layers, BoardId, BoardLayer, Chain, Layer, Quirk, Slot};
use cerastream_hal::{Codec, DecoderCodec, HardwareKind};

use super::capture::{hdmi_capture_route, HdmiCaptureRoute};
use super::platform_plan::PlatformPlan;
use super::{resolve_board, Engine, HardwareProbes};

#[test]
fn default_video_codec_matches_the_platform_chain_for_every_hardware_kind() {
    for kind in [
        HardwareKind::Generic,
        HardwareKind::Jetson,
        HardwareKind::N100,
        HardwareKind::Rk3588,
    ] {
        for board in [None, Some(BoardId::OrangePi5Plus)] {
            let chain = cerastream_hal::platform::chain_for(kind, board);
            let default = chain
                .specific
                .iter()
                .chain(chain.general)
                .find_map(|layer| layer.default_codec);
            let codec = match super::default_video_codec(super::hardware::platform_profile(kind)) {
                cerastream_core::graph::VideoCodec::H264 => Codec::H264,
                cerastream_core::graph::VideoCodec::H265 => Codec::H265,
                cerastream_core::graph::VideoCodec::X264 => {
                    panic!("the default codec must name a platform encoder")
                }
            };
            assert_eq!(Some(codec), default, "{kind:?}/{board:?}");
        }
    }
}

#[test]
fn board_quirk_changes_hdmi_capture_route_without_changing_providers() {
    static CHIP: Layer = Layer {
        quirks: &[],
        ..layers::rk3588::LAYER
    };
    static CHIP_CHAIN: Chain = Chain {
        board: None,
        specific: &[&CHIP, &layers::rockchip_mpp::LAYER],
        general: &[&layers::arm64::LAYER, &layers::generic::LAYER],
        sealed: true,
    };
    static BOARD: BoardLayer = BoardLayer {
        id: "test-hdmirx-board",
        quirks: &[Quirk::SnpsHdmirx],
    };
    static BOARD_CHAIN: Chain = Chain {
        board: Some(&BOARD),
        ..CHIP_CHAIN
    };
    let chip = PlatformPlan::from_chain(HardwareKind::Rk3588, &CHIP_CHAIN);
    let board = PlatformPlan::from_chain(HardwareKind::Rk3588, &BOARD_CHAIN);
    let hdmi = InputKind::HdmiV4l2 {
        device: "/dev/unopened-test-hdmi".into(),
    };

    assert_eq!(hdmi_capture_route(chip, &hdmi), HdmiCaptureRoute::Generic);
    assert_eq!(hdmi_capture_route(board, &hdmi), HdmiCaptureRoute::Hdmirx);
    assert_eq!(
        hdmi_capture_route(board, &InputKind::RtmpLocalhost),
        HdmiCaptureRoute::Generic
    );
    for slot in [
        Slot::Decode(DecoderCodec::H264),
        Slot::Decode(DecoderCodec::H265),
        Slot::Decode(DecoderCodec::Mjpeg),
        Slot::Normalize,
        Slot::Compose,
        Slot::Encode(Codec::H264),
        Slot::Encode(Codec::H265),
        Slot::PreviewEncode,
        Slot::NetworkDecode,
    ] {
        assert_eq!(board.provider(slot), chip.provider(slot), "{slot:?}");
    }
}

#[test]
fn resolve_board_uses_only_the_exact_compatible_board_token() {
    for (compatible, expected) in [
        (
            Some("xunlong,orangepi-5-plus\0rockchip,rk3588"),
            Some(BoardId::OrangePi5Plus),
        ),
        (Some("radxa,rock-5b-plus\0rockchip,rk3588"), None),
        (None, None),
    ] {
        let probes = HardwareProbes {
            device_tree_compatible: Box::new(move || compatible.map(str::to_string)),
            device_tree_model: Box::new(|| Some("Orange Pi 5 Plus".into())),
            dmi_product_name: Box::new(|| None),
        };
        let board = resolve_board(&probes);
        assert_eq!(board, expected, "{compatible:?}");
        let engine = Engine::with_board(Config::default(), HardwareKind::Rk3588, board);
        assert_eq!(engine.plan.board, expected);
        assert!(engine.plan.quirk(Quirk::SnpsHdmirx));
    }
}
