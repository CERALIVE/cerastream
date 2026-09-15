use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::messages::EncoderGateStatus;

use super::Engine;

#[test]
fn opi_measured_4k60_encoder_ladder_matches_golden() {
    // Given the board identity of the accepted item-28 recordings.
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let compatible = "xunlong,orangepi-5-plus\0rockchip,rk3588\0";

    // When the production capability projection runs with that identity.
    let caps = engine
        .capabilities_impl_with_composition(false, Some(compatible))
        .expect("capabilities");

    // Then both codec verdicts and their evidence scope match the committed golden.
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/opi-4k60-encoders.json"
    ))
    .expect("encoder golden");
    assert_eq!(serde_json::to_value(caps.encoders).unwrap(), expected);
}

#[test]
fn unmeasured_board_identities_keep_both_4k60_gates_untested() {
    for compatible in [
        None,
        Some(""),
        Some("rockchip,rk3588\0"),
        Some("radxa,rock-5b-plus\0rockchip,rk3588\0"),
        Some("xunlong,orangepi-5\0rockchip,rk3588s\0"),
        Some("xunlong,orangepi-5-plus-unmeasured\0rockchip,rk3588\0"),
    ] {
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        let caps = engine
            .capabilities_impl_with_composition(false, compatible)
            .expect("capabilities");
        for encoder in caps.encoders {
            assert_eq!(encoder.gates.four_k_60, EncoderGateStatus::Untested);
        }
    }
}

#[test]
fn another_platform_cannot_inherit_opi_4k60_measurements() {
    for platform in [
        HardwareKind::Generic,
        HardwareKind::N100,
        HardwareKind::Jetson,
    ] {
        let engine = Engine::new(Config::default(), platform);
        let caps = engine
            .capabilities_impl_with_composition(false, Some("xunlong,orangepi-5-plus\0"))
            .expect("capabilities");
        for encoder in caps.encoders {
            assert_eq!(encoder.gates.four_k_60, EncoderGateStatus::Untested);
        }
    }
}
