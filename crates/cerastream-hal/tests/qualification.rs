//! Historical board qualification must not spread to another platform or board.

use cerastream_hal::platform::{qualification, BoardId, Qualification};
use cerastream_hal::{Codec, HardwareKind};

#[test]
fn qualification_measures_only_the_recorded_board_for_each_codec() {
    for (codec, expected_reason) in [
        (
            Codec::H264,
            "OPi 5 Plus: Sony FX30/snps_hdmirx NV16 -> NV12, H.264 High 8-bit, \
             3840x2160@60000/1001; 31-minute independent decode PASS (item 28); \
             harness TIMEOUT/124; 60/1 and other boards untested",
        ),
        (
            Codec::H265,
            "OPi 5 Plus: Sony FX30/snps_hdmirx NV16 -> NV12, H.265 Main 8-bit, \
             3840x2160@60000/1001; 31-minute independent decode PASS (item 28); \
             harness TIMEOUT/124; 60/1 and other boards untested",
        ),
    ] {
        assert_eq!(
            qualification(HardwareKind::Rk3588, Some(BoardId::OrangePi5Plus), codec),
            Qualification::Measured {
                reason: expected_reason.to_owned(),
            },
            "{codec:?}",
        );
    }
}

#[test]
fn qualification_keeps_every_other_kind_board_codec_combination_untested() {
    for kind in [
        HardwareKind::Generic,
        HardwareKind::Jetson,
        HardwareKind::N100,
        HardwareKind::Rk3588,
    ] {
        for board in [None, Some(BoardId::OrangePi5Plus)] {
            if kind == HardwareKind::Rk3588 && board == Some(BoardId::OrangePi5Plus) {
                continue;
            }
            for codec in [Codec::H264, Codec::H265] {
                assert_eq!(
                    qualification(kind, board, codec),
                    Qualification::Untested {
                        reason: "board drill todo 36 pending".to_owned(),
                    },
                    "{kind:?}/{board:?}/{codec:?}",
                );
            }
        }
    }
}
