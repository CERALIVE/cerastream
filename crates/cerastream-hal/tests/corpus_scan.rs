//! Corpus-scan guard.
//!
//! For each platform, the HAL's claimed encoder element name(s) must appear in
//! at least 80% of that platform's *encode-bearing* golden fixtures. A fixture
//! is "encode-bearing" when it wires a dynamic-bitrate encoder handle
//! (`name=venc_bps` or `name=venc_kbps`); pure-audio fixtures are excluded.
//!
//! Fixtures are read from the in-repo golden corpus only
//! (`tests/fixtures/pipelines/`); no path escapes the repo root (docs/agents/anti-patterns.md Rule
//! D). This couples the HAL's claims to ceracoder's known-good pipelines.

use std::fs;
use std::path::{Path, PathBuf};

use cerastream_hal::{profile, HardwareKind};

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/pipelines")
}

fn platform_dir(kind: HardwareKind) -> &'static str {
    match kind {
        HardwareKind::Jetson => "jetson",
        HardwareKind::Rk3588 => "rk3588",
        HardwareKind::N100 => "n100",
        HardwareKind::Generic => "generic",
    }
}

struct Coverage {
    encode_bearing: usize,
    with_claimed_element: usize,
}

fn scan(kind: HardwareKind) -> Coverage {
    let p = profile(kind);
    let claimed = [p.h265_encoder().element, p.h264_encoder().element];
    let dir = fixtures_root().join(platform_dir(kind));

    let mut encode_bearing = 0;
    let mut with_claimed_element = 0;
    for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("read_dir {dir:?}: {e}")) {
        let path = entry.expect("dir entry").path();
        if !path.is_file() {
            continue;
        }
        let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
        let bears_encoder = body.contains("name=venc_bps") || body.contains("name=venc_kbps");
        if !bears_encoder {
            continue;
        }
        encode_bearing += 1;
        if claimed.iter().any(|el| body.contains(el)) {
            with_claimed_element += 1;
        }
    }
    Coverage {
        encode_bearing,
        with_claimed_element,
    }
}

#[test]
fn claimed_encoder_present_in_at_least_80pct_of_encode_bearing_fixtures() {
    for kind in [
        HardwareKind::Jetson,
        HardwareKind::Rk3588,
        HardwareKind::N100,
        HardwareKind::Generic,
    ] {
        let c = scan(kind);
        assert!(
            c.encode_bearing > 0,
            "{kind:?}: no encode-bearing fixtures found"
        );
        let ratio = c.with_claimed_element as f64 / c.encode_bearing as f64;
        assert!(
            ratio >= 0.80,
            "{kind:?}: claimed encoder present in {}/{} = {:.1}% of encode-bearing fixtures (< 80%)",
            c.with_claimed_element,
            c.encode_bearing,
            ratio * 100.0,
        );
    }
}
