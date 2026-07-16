//! Profile conformance harness: every registered platform — current and future —
//! is run through the SAME invariant suite, so a new platform added per
//! `docs/adding-a-platform.md` gets baseline validation for free. Platform-
//! specific expectations (exact elements/properties vs the golden corpus) stay
//! in `platform_profiles.rs` / `corpus_scan.rs`; THIS file is only the
//! cross-platform contract.

use cerastream_hal::{profile, profile_for, BitrateUnit, Codec, EncoderSpec, HardwareKind};

/// Every platform the HAL registers, with its canonical identity string.
/// Adding a `HardwareKind` variant without extending this list is caught by
/// `selector_is_exhaustive` below.
const ALL: &[(HardwareKind, &str)] = &[
    (HardwareKind::Jetson, "jetson"),
    (HardwareKind::Rk3588, "rk3588"),
    (HardwareKind::N100, "n100"),
    (HardwareKind::Generic, "generic"),
];

/// Compile-time exhaustiveness witness: a new `HardwareKind` variant fails this
/// match until the platform is added to `ALL` (and so to every test here).
fn witness(kind: HardwareKind) -> HardwareKind {
    match kind {
        HardwareKind::Jetson
        | HardwareKind::Rk3588
        | HardwareKind::N100
        | HardwareKind::Generic => kind,
    }
}

#[test]
fn selector_is_exhaustive() {
    for (kind, _) in ALL {
        assert_eq!(witness(*kind), *kind);
    }
}

fn assert_encoder_well_formed(kind: HardwareKind, label: &str, spec: &EncoderSpec) {
    assert!(
        !spec.element.is_empty(),
        "{kind:?}: {label} element must be named"
    );
    assert!(
        !spec.bitrate.element_name.is_empty(),
        "{kind:?}: {label} bitrate property must be named"
    );
    // The GObject property the runtime bitrate write targets — distinct from the
    // element instance name above. Unset here is the exact bug that silently
    // no-ops live bitrate control on an encoder whose property is not `bitrate`
    // (RK3588's `mpp*` → `bps`); a future 5th platform that forgets it trips here.
    assert!(
        !spec.bitrate.gobject_property.is_empty(),
        "{kind:?}: {label} GObject bitrate property must be named"
    );
    // The bitrate property name encodes its unit; a mismatch silently feeds the
    // encoder values off by 1000x.
    let expected_name = match spec.bitrate.unit {
        BitrateUnit::BitsPerSecond => "venc_bps",
        BitrateUnit::KilobitsPerSecond => "venc_kbps",
    };
    assert_eq!(
        spec.bitrate.element_name, expected_name,
        "{kind:?}: {label} bitrate unit/name mismatch"
    );
    // Static properties: non-empty keys, no duplicates (a duplicate would
    // silently override during graph realization).
    let mut keys: Vec<&str> = spec.static_properties.iter().map(|(k, _)| *k).collect();
    assert!(
        keys.iter().all(|k| !k.is_empty()),
        "{kind:?}: {label} has an empty property key"
    );
    keys.sort_unstable();
    let before = keys.len();
    keys.dedup();
    assert_eq!(
        before,
        keys.len(),
        "{kind:?}: {label} has duplicate static properties"
    );
}

#[test]
fn every_profile_round_trips_and_is_well_formed() {
    for (kind, identity) in ALL {
        let p = profile(*kind);
        assert_eq!(p.hardware(), *kind, "profile/hardware round trip");

        let by_identity = profile_for(identity).expect("canonical identity parses");
        assert_eq!(by_identity.hardware(), *kind, "identity {identity}");
        // Identity parsing is case-insensitive.
        let upper = identity.to_uppercase();
        assert_eq!(
            profile_for(&upper).expect("uppercase parses").hardware(),
            *kind
        );

        let h265 = p.h265_encoder();
        let h264 = p.h264_encoder();
        assert_eq!(h265.codec, Codec::H265, "{kind:?}: h265 spec codec");
        assert_eq!(h264.codec, Codec::H264, "{kind:?}: h264 spec codec");
        assert_ne!(
            h265.element, h264.element,
            "{kind:?}: codec specs must name distinct elements"
        );
        assert_encoder_well_formed(*kind, "h265", &h265);
        assert_encoder_well_formed(*kind, "h264", &h264);

        // The default encoder must be one of the two published specs, and a
        // platform that does not support H.265 may not default to it.
        let default = p.default_encoder();
        assert!(
            default.element == h265.element || default.element == h264.element,
            "{kind:?}: default encoder must be h264 or h265 spec"
        );
        let caps = p.capabilities();
        if !caps.supports_h265 {
            assert_eq!(
                default.codec,
                Codec::H264,
                "{kind:?}: no-H.265 platform must default to H.264"
            );
        }

        assert!(
            p.source_caps_preference().starts_with("video/x-raw"),
            "{kind:?}: source caps must be a raw-video preference"
        );
        assert!(
            !p.convert_chain().iter().any(|e| e.is_empty()),
            "{kind:?}: convert chain entries must be named"
        );
    }
}

#[test]
fn unknown_identity_never_falls_back() {
    for bogus in ["", "raspberrypi5", "JETSON ORIN", "generic-ish"] {
        assert!(
            profile_for(bogus).is_err(),
            "identity {bogus:?} must be a typed error, not a silent profile"
        );
    }
}
