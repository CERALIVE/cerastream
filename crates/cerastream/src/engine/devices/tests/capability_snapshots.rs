//! Freeze the platform capability wire report before the platform-layer refactor.
//! Audio backends, mix factories, the converter probe and PipeWire availability depend on
//! the host; every other field stays in the byte-exact snapshot.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::sources::{
    CapsSummary, DeviceRegistry, DiscoveredDevice, NullSink, PlatformHints,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::constants::{
    AUDIO_MIX_FEATURE, AUDIO_MIX_SOURCE_FOLLOW_FEATURE, COMPOSITION_FEATURE,
    PIPEWIRE_CAPTURE_FEATURE,
};

use super::Engine;

#[test]
fn capability_snapshots_match_each_platform_board_and_composition_state() {
    for (kind, board, compatible) in [
        (HardwareKind::Generic, "", None),
        (HardwareKind::Jetson, "", None),
        (HardwareKind::N100, "", None),
        (HardwareKind::Rk3588, "", None),
        (
            HardwareKind::Rk3588,
            "-opi5plus",
            Some("xunlong,orangepi-5-plus\0rockchip,rk3588"),
        ),
        (
            HardwareKind::Rk3588,
            "-rock5bplus",
            Some("radxa,rock-5b-plus\0rockchip,rk3588"),
        ),
    ] {
        let readiness: &[bool] = match kind {
            HardwareKind::Rk3588 => &[false, true],
            HardwareKind::Generic | HardwareKind::Jetson | HardwareKind::N100 => &[false],
        };
        for &composition_ready in readiness {
            let engine = Engine::new(Config::default(), kind);
            if composition_ready {
                let mut registry =
                    DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
                let now = Instant::now();
                for (id, media_type) in [
                    ("/dev/video0", "video/x-raw"),
                    ("/dev/video1", "image/jpeg"),
                ] {
                    let device = DiscoveredDevice::video("Capture", id)
                        .with_caps(CapsSummary {
                            media_types: vec![media_type.to_owned()],
                            ..Default::default()
                        })
                        .with_hints(PlatformHints {
                            driver: (media_type == "video/x-raw").then(|| "snps_hdmirx".to_owned()),
                            ..Default::default()
                        });
                    registry.observe_added(device, now);
                }
                registry.flush(now);
                *engine.device_registry.lock().expect("registry lock") = registry;
            }
            let caps = engine
                .capabilities_impl_with_composition(composition_ready, compatible)
                .expect("capabilities");
            let mut value = serde_json::to_value(caps).expect("capability JSON");
            value.as_object_mut().unwrap().remove("audio_backends");
            value.as_object_mut().unwrap().remove("audio_mix");
            value["platform"]
                .as_object_mut()
                .unwrap()
                .remove("converter");
            let features = value["features"].as_array_mut().expect("feature array");
            features.retain(|feature| {
                feature != PIPEWIRE_CAPTURE_FEATURE
                    && feature != AUDIO_MIX_FEATURE
                    && feature != AUDIO_MIX_SOURCE_FOLLOW_FEATURE
            });
            assert_eq!(
                features
                    .iter()
                    .any(|feature| feature == COMPOSITION_FEATURE),
                composition_ready,
                "{kind:?}{board}: composition follows readiness and eligible inventory"
            );
            let suffix = if composition_ready {
                "-composition"
            } else {
                ""
            };
            let name = format!("{}{board}{suffix}", kind.as_str());
            let actual = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
            assert_snapshot(&name, &actual);
        }
    }
}

fn assert_snapshot(name: &str, actual: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/capabilities");
    let path = dir.join(format!("{name}.json"));
    if std::env::var("UPDATE_FIXTURES").as_deref() == Ok("1") {
        fs::create_dir_all(&dir).expect("create capability fixture directory");
        fs::write(&path, actual).expect("write capability snapshot");
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "read {}: {error}; generate with UPDATE_FIXTURES=1",
            path.display()
        )
    });
    if expected != actual {
        for (line, (expected, actual)) in expected.lines().zip(actual.lines()).enumerate() {
            assert_eq!(
                expected,
                actual,
                "capability snapshot {name}.json differs at line {}",
                line + 1
            );
        }
        panic!("capability snapshot {name}.json differs in length or trailing newline");
    }
}
