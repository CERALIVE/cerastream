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
    same_physical_group, CapsEntry, DeviceKind, DiscoveredDevice, DvMode, DvProbe, PlatformHints,
};
use cerastream_ipc::messages::{CaptureDeviceKind, ListDevicesResult, MediaClass};

use crate::engine::devices::{map_devices_with, no_deliverable_verdict};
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

/// The ADR-0008 group keys the sysfs walk resolves for those same two ports —
/// the `usb:<sysfs-basename>` namespace, which does NOT coincide with the port
/// paths above. Derivation itself is unit-tested in `sources::physical_group`;
/// here the keys are inputs, exactly as the discovery path caches them.
const GROUP_A: &str = "usb:5-1";
const GROUP_B: &str = "usb:5-2";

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
/// `port` the physical port path `PlatformHints::bus` carries, and `group` the
/// ADR-0008 key `monitor::to_discovered` resolved by walking sysfs AT DISCOVERY
/// — a cached fact on the record, never re-derived downstream.
fn uvc_camera(
    display_name: &str,
    node: &str,
    serial: &str,
    port: &str,
    group: &str,
) -> DiscoveredDevice {
    DiscoveredDevice::new(
        DeviceKind::Video,
        display_name,
        Some(node.to_string()),
        Some(serial.to_string()),
    )
    .with_physical_group_id(group)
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
fn uvc_camera_audio(card_id: &str, node: &str, port: &str, group: &str) -> DiscoveredDevice {
    DiscoveredDevice::audio("USB Audio", node)
        .with_alsa_card_id(card_id)
        .with_physical_group_id(group)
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
        devices: map_devices_with(&merged, |_| board_dv_signal(), no_deliverable_verdict),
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
        osmo_on_port_a(),
        uvc_camera_audio("Pocket3", "hw:1,0", PORT_A, GROUP_A),
        onboard_audio(),
    ]
}

fn osmo_on_port_a() -> DiscoveredDevice {
    uvc_camera(
        "DJI Osmo Pocket 3",
        "/dev/video1",
        PLACEHOLDER_SERIAL,
        PORT_A,
        GROUP_A,
    )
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
            present: registry_without_the_held_camera(),
            held: vec![osmo_on_port_a()],
        },
        // TWO cameras of the same model on DISTINCT ports, shipping the SAME
        // placeholder serial (live board evidence, 2026-07-28), each with its own
        // audio interface. Today both rows carry an IDENTICAL `stable_id` — the
        // collision ADR-0008 cites as the reason a group key must be topology,
        // never serial.
        Case {
            name: "identical_cameras_placeholder_serial",
            present: vec![
                osmo_on_port_a(),
                uvc_camera_audio("Pocket3", "hw:1,0", PORT_A, GROUP_A),
                uvc_camera(
                    "DJI Osmo Pocket 3",
                    "/dev/video2",
                    PLACEHOLDER_SERIAL,
                    PORT_B,
                    GROUP_B,
                ),
                uvc_camera_audio("Pocket3_1", "hw:2,0", PORT_B, GROUP_B),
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
    let wire = map_devices_with(
        &mixed_devices(),
        |_| board_dv_signal(),
        no_deliverable_verdict,
    );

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
        uvc_camera(
            "DJI Osmo Pocket 3",
            "/dev/video1",
            PLACEHOLDER_SERIAL,
            "5-1",
            GROUP_A,
        ),
        uvc_camera(
            "DJI Osmo Pocket 3",
            "/dev/video2",
            PLACEHOLDER_SERIAL,
            "5-2",
            GROUP_B,
        ),
    ];
    let wire = map_devices_with(&devices, |_| board_dv_signal(), no_deliverable_verdict);

    assert_eq!(
        wire[0].stable_id, wire[1].stable_id,
        "a vendor placeholder serial makes `usb:<vid>:<pid>:<serial>` collide — \
         the reason ADR-0008's group key is topology-only"
    );
    // And the field that closes that gap does separate them.
    assert_ne!(wire[0].physical_group_id, wire[1].physical_group_id);
}

// --- ADR-0008 todo 8: the field is additive, and it survives a held device ---

/// The registry AFTER libuvc took the camera: `uvcvideo` is detached, so
/// `/dev/video1` is gone from the snapshot entirely.
fn registry_without_the_held_camera() -> Vec<DiscoveredDevice> {
    mixed_devices()
        .into_iter()
        .filter(|d| d.path.as_deref() != Some("/dev/video1"))
        .collect()
}

/// The same record with the ADR-0008 fields cleared — what a producer built
/// before this change emitted, byte for byte.
fn without_group(mut device: DiscoveredDevice) -> DiscoveredDevice {
    device.physical_group_id = None;
    device.hardware_serial = None;
    device
}

fn render_legacy(case: &Case) -> String {
    let merged = merge_held(
        case.present.iter().cloned().map(without_group).collect(),
        &case
            .held
            .iter()
            .cloned()
            .map(without_group)
            .collect::<Vec<_>>(),
    );
    format!(
        "{}\n",
        serde_json::to_string_pretty(&ListDevicesResult {
            devices: map_devices_with(&merged, |_| board_dv_signal(), no_deliverable_verdict),
        })
        .unwrap()
    )
}

/// The additive proof, asserted rather than eyeballed: the wire payload with the
/// new fields populated is the legacy payload with `physical_group_id` lines
/// INSERTED and nothing else. Any reordering, or any value change in an existing
/// field, shows up here as a non-matching line.
///
/// The comparison ignores a line's trailing comma, which is a JSON punctuation
/// artifact of appending a key — `"stable_id": "x"` gaining a comma is not a
/// change to `stable_id`.
#[test]
fn the_physical_group_id_is_the_only_new_key_on_the_wire() {
    for case in cases() {
        let legacy = render_legacy(&case);
        let current = render(&case);

        let mut old = legacy.lines().map(strip_comma);
        let mut pending = old.next();
        for line in current.lines() {
            if pending.as_deref() == Some(strip_comma(line).as_str()) {
                pending = old.next();
                continue;
            }
            assert!(
                line.trim_start().starts_with("\"physical_group_id\":"),
                "{}: unexpected wire change\n  - legacy: {:?}\n  + actual: {line}",
                case.name,
                pending,
            );
        }
        assert_eq!(pending, None, "{}: a legacy line vanished", case.name);
    }
}

fn strip_comma(line: &str) -> String {
    line.trim_end().trim_end_matches(',').to_string()
}

/// The timing property the whole design rests on: the group id is resolved once,
/// at discovery, and CACHED on the record — so it survives the device losing the
/// sysfs node it was derived from.
///
/// While libuvc drives the camera its `uvcvideo` driver is detached and
/// `/sys/class/video4linux/video1` no longer exists. The registry has therefore
/// dropped the row (asserted below, so the value provably cannot come from
/// there); `merge_held` puts back the snapshot taken while the node WAS present,
/// and the cached key rides along. A walk performed here instead would answer
/// `None` for exactly the device being streamed.
#[test]
fn a_held_libuvc_camera_keeps_the_group_id_it_was_discovered_with() {
    let present = registry_without_the_held_camera();
    assert!(
        present
            .iter()
            .all(|d| d.path.as_deref() != Some("/dev/video1")),
        "the held camera must be absent from the registry for this to prove anything",
    );

    let wire = map_devices_with(
        &merge_held(present, &[osmo_on_port_a()]),
        |_| board_dv_signal(),
        no_deliverable_verdict,
    );
    let camera = wire
        .iter()
        .find(|d| d.device_path == "/dev/video1")
        .expect("the held camera is still listed");
    let camera_audio = wire
        .iter()
        .find(|d| d.device_path == "hw:1,0")
        .expect("its audio interface is listed");

    assert_eq!(camera.physical_group_id.as_deref(), Some(GROUP_A));
    // And the relation the field exists for still holds while streaming.
    assert!(same_physical_group(
        camera.physical_group_id.as_deref(),
        camera_audio.physical_group_id.as_deref(),
    ));
    // The two non-USB sources stay ungrouped, and stay unmatched.
    let hdmirx = wire
        .iter()
        .find(|d| d.device_path == "/dev/video0")
        .expect("the HDMI-RX port is listed");
    assert_eq!(hdmirx.physical_group_id, None);
    assert!(!same_physical_group(
        hdmirx.physical_group_id.as_deref(),
        camera.physical_group_id.as_deref(),
    ));
}

// --- Todo 18: the per-device MODE contract ----------------------------------

/// The committed pre-0.11.0 projection, kept as an explicit golden so the
/// `modes` addition is provably additive against bytes that were REAL, not
/// against a re-derivation of the current code.
fn baseline_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/device-projection-0.10.0")
}

/// Strip the `modes` block from a rendered projection, reproducing what a 0.10.0
/// engine emitted.
///
/// Done on the TEXT, not by round-tripping through `serde_json::Value`, because a
/// `Value` re-serialization sorts keys alphabetically — which would silently
/// destroy the field ORDER this test exists to pin.
fn without_modes(rendered: &str) -> String {
    let mut out = String::new();
    let mut skipping_until: Option<String> = None;
    for line in rendered.lines() {
        if let Some(close) = &skipping_until {
            if line == *close {
                skipping_until = None;
            }
            continue;
        }
        if let Some(indent) = line.strip_suffix("\"modes\": [") {
            skipping_until = Some(format!("{indent}],"));
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The additive proof for `modes`, asserted against COMMITTED 0.10.0 bytes:
/// deleting the new key from today's projection reproduces the old payload
/// exactly — same fields, same values, same order.
///
/// This is the guarantee every existing CeraUI build depends on. A reordering, a
/// renamed field, or a changed `kind` would surface here as a diff.
#[test]
fn deleting_modes_reproduces_the_pre_0_11_0_payload_byte_for_byte() {
    for case in cases() {
        let expected = fs::read_to_string(baseline_dir().join(format!("{}.json", case.name)))
            .expect("the committed 0.10.0 baseline exists");
        let actual = without_modes(&render(&case));
        assert_eq!(
            expected,
            actual,
            "{}: the modes addition is NOT additive\n{}",
            case.name,
            first_diff(&expected, &actual)
        );
    }
}

/// The whole point of the contract, on the real device that motivated it.
///
/// The Osmo carries H.264 and MJPEG on ONE node. Before this change it was
/// classified `uvc_h264` by precedence and its MJPEG ladder was unreachable — the
/// operator could not select it at all. Now both families are listed, each with
/// its OWN ladder, and the scalar `kind` is unchanged.
#[test]
fn a_dual_format_camera_lists_both_families_each_with_its_own_ladder() {
    let wire = map_devices_with(
        &mixed_devices(),
        |_| board_dv_signal(),
        no_deliverable_verdict,
    );
    let camera = wire
        .iter()
        .find(|d| d.device_path == "/dev/video1")
        .expect("the Osmo is listed");

    let modes = camera
        .modes
        .as_ref()
        .expect("a dual-format camera has modes");
    let families: Vec<&str> = modes.iter().map(|m| m.media_type.as_str()).collect();
    assert_eq!(
        families,
        vec!["video/x-h264", "image/jpeg"],
        "both families are offered, in precedence order"
    );

    // Backcompat: the scalar kind is untouched, and is the FIRST mode.
    assert_eq!(camera.kind, Some(CaptureDeviceKind::UvcH264));
    assert_eq!(camera.kind, Some(modes[0].pipeline_kind));

    // Each ladder is its own, never the union — the invariant that keeps the
    // engine from advertising a mode the device cannot deliver.
    for mode in modes {
        assert!(
            !mode.caps.is_empty(),
            "a listed mode must carry a startable ladder"
        );
        assert!(
            mode.caps
                .iter()
                .all(|c| c.media_type.as_deref() == Some(mode.media_type.as_str())),
            "mode '{}' leaked another media type's caps into its ladder",
            mode.media_type
        );
    }
}

/// The `/dev/video2` rule, straight from the board: the Osmo's second node is a
/// METADATA node that advertises zero formats. It must never appear as a
/// selectable mode — starting it could only ever fail.
#[test]
fn a_node_advertising_no_formats_contributes_no_mode() {
    let metadata_node = DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video2");
    let wire = map_devices_with(
        &[metadata_node],
        |_| board_dv_signal(),
        no_deliverable_verdict,
    );

    assert_eq!(
        wire[0].modes, None,
        "a formatless node offers no mode at all — not even an empty list"
    );
}

/// A PipeWire node whose provider advertises a device address, as
/// `monitor::to_discovered` records it: an address, and no card, path or serial.
fn addressed_audio_node() -> DiscoveredDevice {
    DiscoveredDevice::new(DeviceKind::Audio, "Studio Headset", None, None)
        .with_id("bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit")
        .with_device_address("AA:BB:CC:DD:EE:FF")
}

/// The address reaches the wire verbatim, and reaches ONLY the row that
/// published one. Every other row in the same projection stays byte-identical to
/// the snapshot fixtures, which is what makes the field additive rather than a
/// new key on every device.
#[test]
fn an_advertised_device_address_reaches_the_wire_and_only_its_own_row() {
    let mut devices = mixed_devices();
    devices.push(addressed_audio_node());
    let wire = map_devices_with(&devices, |_| board_dv_signal(), no_deliverable_verdict);

    let addressed = wire
        .iter()
        .find(|d| d.input_id == "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit")
        .expect("the addressed node is listed");
    assert_eq!(
        addressed.device_address.as_deref(),
        Some("AA:BB:CC:DD:EE:FF"),
        "the address is projected verbatim, not parsed or re-derived"
    );

    for device in wire.iter().filter(|d| d.input_id != addressed.input_id) {
        assert_eq!(
            device.device_address, None,
            "'{}' published no address and must report none",
            device.display_name
        );
    }
}

/// An absent address must not serialize at all — an explicit `null` is a new key
/// every existing consumer has no schema for, which is exactly what the
/// committed projection fixtures would catch one release too late.
#[test]
fn an_absent_device_address_stays_off_the_wire() {
    let json = serde_json::to_string(&ListDevicesResult {
        devices: map_devices_with(
            &mixed_devices(),
            |_| board_dv_signal(),
            no_deliverable_verdict,
        ),
    })
    .unwrap();

    assert!(
        !json.contains("device_address"),
        "no device here advertises an address: {json}"
    );
}

/// An audio row is not a capture-mode surface. Offering it modes would invite a
/// caller to send `input_mode` for a device that has none.
#[test]
fn an_audio_device_reports_no_modes() {
    let wire = map_devices_with(
        &mixed_devices(),
        |_| board_dv_signal(),
        no_deliverable_verdict,
    );
    for device in wire.iter().filter(|d| d.media_class == MediaClass::Audio) {
        assert_eq!(
            device.modes, None,
            "audio device '{}' must not advertise capture modes",
            device.display_name
        );
    }
}
