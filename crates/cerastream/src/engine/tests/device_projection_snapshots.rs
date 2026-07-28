//! Characterization snapshots of the `list-devices` PROJECTION — the pure
//! `merge_held` → `map_devices_with` chain `Engine::list_devices_result` runs
//! (`held_devices.rs`), pinned as committed golden fixtures under
//! `tests/fixtures/device-projection/`.
//!
//! This is a GREEN-FIRST characterization test (device-quality wave 3, todo 7):
//! it records what the wire projection produces TODAY, before ADR-0008's
//! `physical_group_id` exists, so the todo-8 field addition is PROVABLY additive
//! — every byte of every existing field must survive it, and the only legal diff
//! is one new key per device.
//!
//! It follows the `cerastream-ipc` `dispatch_snapshots.rs` harness exactly:
//! fixtures are COMPARED, not regenerated on every run, so an unintended change
//! to naming, capability projection, device classification or held-device merge
//! fails with a line diff. Regenerate deliberately with
//! `UPDATE_FIXTURES=1 cargo test -p cerastream`.
//!
//! Determinism: the DV-timings probe is INJECTED (`map_devices_with`), so no
//! fixture depends on a `/dev/video*` node, an ioctl, or any host state.

use std::fs;
use std::path::PathBuf;

use cerastream_core::sources::{
    CapsEntry, DeviceKind, DiscoveredDevice, DvMode, DvProbe, PlatformHints,
};
use cerastream_ipc::messages::ListDevicesResult;

use crate::engine::devices::map_devices_with;
use crate::engine::held_devices::merge_held;

// --- the fake device registries ---------------------------------------------

/// The serial the Osmo Pocket 3 actually reports on the board (2026-07-28): a
/// vendor PLACEHOLDER, identical on every unit of the model.
const PLACEHOLDER_SERIAL: &str = "123456789ABCDEF";

/// Two distinct physical USB ports, in the `PlatformHints::bus` namespace the
/// v4l2 provider publishes — note this is the controller-relative port path, NOT
/// the `usb:5-1` sysfs basename ADR-0008's group key uses. The two namespaces do
/// not coincide, which is why the group key cannot be derived from this hint.
const PORT_A: &str = "usb-xhci-hcd.0.auto-1.2";
const PORT_B: &str = "usb-xhci-hcd.0.auto-1.3";

/// The board's SoC HDMI-RX port: NON-USB (no `idVendor`/`idProduct` ancestor),
/// and its caps are v4l2 RANGE bounds because a receiver enumerates no discrete
/// modes. The one device in these fixtures whose future `physical_group_id` is
/// `None` on the video side.
fn soc_hdmirx() -> DiscoveredDevice {
    DiscoveredDevice::video("rk_hdmirx", "/dev/video0")
        .with_caps_entries(vec![CapsEntry::new("video/x-raw")
            .dims(32768, 32768)
            .framerate("0/1")
            .framerate("2147483647/1")])
        .with_hints(PlatformHints {
            api: Some("v4l2".to_string()),
            driver: Some("rk_hdmirx".to_string()),
            bus: Some("fdee0000.hdmirx-controller".to_string()),
            ..PlatformHints::default()
        })
}

/// A UVC camera on a USB port. `serial` is GStreamer's udev-style `ID_SERIAL`,
/// `port` the physical port path `PlatformHints::bus` carries.
fn uvc_camera(display_name: &str, node: &str, serial: &str, port: &str) -> DiscoveredDevice {
    DiscoveredDevice::new(
        DeviceKind::Video,
        display_name,
        Some(node.to_string()),
        Some(serial.to_string()),
    )
    .with_caps_entries(vec![
        CapsEntry::new("video/x-h264")
            .dims(1920, 1080)
            .framerate("30/1")
            .framerate("25/1"),
        CapsEntry::new("image/jpeg")
            .dims(1280, 720)
            .framerate("30/1"),
    ])
    .with_hints(PlatformHints {
        api: Some("v4l2".to_string()),
        driver: Some("uvcvideo".to_string()),
        bus: Some(port.to_string()),
        vendor_id: Some("2ca3".to_string()),
        product_id: Some("0023".to_string()),
        object_path: Some(format!("v4l2:{node}")),
    })
}

/// The SAME physical USB device's audio interface — a distinct ALSA card that
/// shares the camera's USB topology path. This is the pair ADR-0008's
/// `physical_group_id` is designed to relate; today NOTHING on the wire links
/// them, which is precisely what these fixtures record.
///
/// It carries NO serial and NO `vendor_id`/`product_id`: those come from
/// PipeWire/gudev property keys (`props.rs`), and the device image ships neither
/// — `alsadeviceprovider` publishes only `alsa.*`. That absence is exactly why
/// ADR-0008 walks sysfs instead of reading provider props.
fn uvc_camera_audio(card_id: &str, node: &str, port: &str) -> DiscoveredDevice {
    DiscoveredDevice::audio("USB Audio", node)
        .with_alsa_card_id(card_id)
        .with_hints(PlatformHints {
            api: Some("alsa".to_string()),
            driver: Some("snd_usb_audio".to_string()),
            bus: Some(format!("{card_id} at {port}, high speed")),
            ..PlatformHints::default()
        })
}

/// The board's onboard analog codec: no USB ancestor at all, so its future
/// `physical_group_id` is `None` and it can never auto-match a camera.
fn onboard_audio() -> DiscoveredDevice {
    DiscoveredDevice::audio("Analog", "hw:0,0")
        .with_alsa_card_id("rockchipes8388")
        .with_hints(PlatformHints {
            api: Some("alsa".to_string()),
            driver: Some("ES8323".to_string()),
            bus: Some("rockchip,es8388 at fe470000.i2s".to_string()),
            ..PlatformHints::default()
        })
}

/// The signal the board's HDMI-RX reports with a camera plugged in: 1080p59.94.
/// Injected, so the fixture never depends on an ioctl.
fn board_dv_signal() -> DvProbe {
    DvProbe::Locked(DvMode {
        width: 1920,
        height: 1080,
        framerate: "60000/1001".to_string(),
    })
}

// --- the fixture harness ----------------------------------------------------

/// One characterization case: a registry snapshot plus the devices the engine
/// holds open through libuvc, exactly the two inputs
/// `Engine::list_devices_result` combines.
struct Case {
    /// Fixture file stem (`<name>.json`).
    name: &'static str,
    present: Vec<DiscoveredDevice>,
    held: Vec<DiscoveredDevice>,
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/device-projection")
}

/// Run the real projection and render the `list-devices` result as pretty JSON —
/// the exact payload a client receives.
fn render(case: &Case) -> String {
    let merged = merge_held(case.present.clone(), &case.held);
    let result = ListDevicesResult {
        devices: map_devices_with(&merged, |_| board_dv_signal()),
    };
    format!("{}\n", serde_json::to_string_pretty(&result).unwrap())
}

/// Compare `actual` to the committed fixture, or (re)write it under
/// `UPDATE_FIXTURES=1`. On mismatch, panic with the first differing line.
fn assert_snapshot(name: &str, actual: &str) {
    let path = fixtures_dir().join(format!("{name}.json"));
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!("missing fixture {name}.json — run with UPDATE_FIXTURES=1 to generate")
    });
    if actual != expected {
        let diff = first_diff(&expected, actual);
        panic!("device-projection snapshot mismatch for {name}.json:\n{diff}");
    }
}

/// Report the first differing line between `expected` and `actual`.
fn first_diff(expected: &str, actual: &str) -> String {
    for (i, (e, a)) in expected.lines().zip(actual.lines()).enumerate() {
        if e != a {
            return format!("  line {}:\n  - expected: {e}\n  + actual:   {a}", i + 1);
        }
    }
    format!(
        "  line count differs: expected {} lines, actual {} lines",
        expected.lines().count(),
        actual.lines().count()
    )
}

// --- the enumerated case set ------------------------------------------------

/// A camera and its own audio interface on USB port `5-1`, plus the SoC HDMI-RX
/// and the onboard codec — one device of each `physical_group_id` outcome
/// ADR-0008 defines (a USB group, and the two `None` sources).
fn mixed_devices() -> Vec<DiscoveredDevice> {
    vec![
        soc_hdmirx(),
        uvc_camera(
            "DJI Osmo Pocket 3",
            "/dev/video1",
            PLACEHOLDER_SERIAL,
            PORT_A,
        ),
        uvc_camera_audio("Pocket3", "hw:1,0", PORT_A),
        onboard_audio(),
    ]
}

fn cases() -> Vec<Case> {
    vec![
        // Nothing held: the plain registry projection, video + audio.
        Case {
            name: "mixed_video_audio.unheld",
            present: mixed_devices(),
            held: Vec::new(),
        },
        // The camera is driven through libuvc, so `uvcvideo` is detached and its
        // v4l2 node is gone from the registry. `merge_held` puts it back — the
        // held row must project IDENTICALLY to the unheld one.
        Case {
            name: "mixed_video_audio.held_libuvc_camera",
            present: mixed_devices()
                .into_iter()
                .filter(|d| d.path.as_deref() != Some("/dev/video1"))
                .collect(),
            held: vec![uvc_camera(
                "DJI Osmo Pocket 3",
                "/dev/video1",
                PLACEHOLDER_SERIAL,
                PORT_A,
            )],
        },
        // TWO cameras of the same model on DISTINCT ports, shipping the SAME
        // placeholder serial (live board evidence, 2026-07-28), each with its own
        // audio interface. Today both rows carry an IDENTICAL `stable_id` — the
        // collision ADR-0008 cites as the reason a group key must be topology,
        // never serial.
        Case {
            name: "identical_cameras_placeholder_serial",
            present: vec![
                uvc_camera(
                    "DJI Osmo Pocket 3",
                    "/dev/video1",
                    PLACEHOLDER_SERIAL,
                    PORT_A,
                ),
                uvc_camera_audio("Pocket3", "hw:1,0", PORT_A),
                uvc_camera(
                    "DJI Osmo Pocket 3",
                    "/dev/video2",
                    PLACEHOLDER_SERIAL,
                    PORT_B,
                ),
                uvc_camera_audio("Pocket3_1", "hw:2,0", PORT_B),
            ],
            held: Vec::new(),
        },
        // The degenerate input: no devices at all.
        Case {
            name: "empty_registry",
            present: Vec::new(),
            held: Vec::new(),
        },
    ]
}

#[test]
fn list_devices_projection_matches_its_committed_snapshots() {
    for case in cases() {
        assert_snapshot(case.name, &render(&case));
    }
}

/// The projection is a pure function of its inputs: two runs over the same
/// registry produce byte-identical wire output. Without this, a `HashMap`
/// iteration order leaking into the `#N` de-duplication suffix would make the
/// snapshots above flaky rather than characterizing.
#[test]
fn the_projection_is_deterministic_across_runs() {
    for case in cases() {
        assert_eq!(render(&case), render(&case), "{} is stable", case.name);
    }
}

/// The two facts todo 8 changes, asserted directly rather than only implied by
/// the JSON: today NOTHING on the wire relates a camera to its own audio
/// interface, and two identical cameras on different ports are indistinguishable
/// by `stable_id`. Both are the gap ADR-0008 closes.
#[test]
fn no_wire_field_today_relates_a_camera_to_its_own_audio_interface() {
    let wire = map_devices_with(&mixed_devices(), |_| board_dv_signal());

    let camera = wire
        .iter()
        .find(|d| d.device_path == "/dev/video1")
        .expect("the camera is listed");
    let camera_audio = wire
        .iter()
        .find(|d| d.device_path == "hw:1,0")
        .expect("its audio interface is listed");

    // They ARE the same USB device, yet every wire identity differs.
    assert_ne!(camera.input_id, camera_audio.input_id);
    assert_ne!(camera.stable_id, camera_audio.stable_id);
    assert_ne!(camera.device_path, camera_audio.device_path);
}

#[test]
fn identical_cameras_with_a_placeholder_serial_collide_on_stable_id_today() {
    let devices = vec![
        uvc_camera("DJI Osmo Pocket 3", "/dev/video1", "123456789ABCDEF", "5-1"),
        uvc_camera("DJI Osmo Pocket 3", "/dev/video2", "123456789ABCDEF", "5-2"),
    ];
    let wire = map_devices_with(&devices, |_| board_dv_signal());

    assert_eq!(
        wire[0].stable_id, wire[1].stable_id,
        "a vendor placeholder serial makes `usb:<vid>:<pid>:<serial>` collide — \
         the reason ADR-0008's group key is topology-only"
    );
}
