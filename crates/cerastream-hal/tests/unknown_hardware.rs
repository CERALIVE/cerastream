//! Unknown-hardware contract.
//!
//! An unrecognised setup-identity string yields a typed [`UnknownPlatform`]
//! error — never a panic, never a silent fall-back to the `Generic` profile.

use cerastream_hal::{profile_for, HardwareKind, UnknownPlatform};

#[test]
fn known_identities_resolve_to_their_profiles() {
    assert_eq!(
        profile_for("jetson").unwrap().hardware(),
        HardwareKind::Jetson
    );
    assert_eq!(
        profile_for("rk3588").unwrap().hardware(),
        HardwareKind::Rk3588
    );
    assert_eq!(profile_for("n100").unwrap().hardware(), HardwareKind::N100);
    assert_eq!(
        profile_for("generic").unwrap().hardware(),
        HardwareKind::Generic
    );
    // Resolved profile carries real platform data, not a stub.
    assert_eq!(
        profile_for("jetson").unwrap().h265_encoder().element,
        "nvv4l2h265enc"
    );
}

#[test]
fn unknown_identity_is_typed_error_not_generic_fallback() {
    let err = profile_for("raspberrypi")
        .err()
        .expect("unknown identity must error");
    assert_eq!(
        err,
        UnknownPlatform {
            identity: "raspberrypi".to_string(),
        }
    );
    // Explicitly not a silent Generic fallback.
    assert!(profile_for("raspberrypi").is_err());
    // Empty and near-miss strings also error rather than defaulting.
    assert!(profile_for("").is_err());
    assert!(profile_for("x264").is_err());
    assert!(profile_for("nvidia").is_err());
}

#[test]
fn from_identity_trims_and_is_case_insensitive() {
    assert_eq!(
        HardwareKind::from_identity("  Jetson ").unwrap(),
        HardwareKind::Jetson
    );
    assert_eq!(
        HardwareKind::from_identity("RK3588").unwrap(),
        HardwareKind::Rk3588
    );
}
