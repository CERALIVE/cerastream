//! v4l2loopback hotplug integration (the `gst` feature).
//!
//! Loads a `v4l2loopback` node, asserts the `GstDeviceMonitor`-driven registry
//! surfaces a `DeviceAdded` for it within 2 s, unloads it, and asserts a matching
//! `DeviceRemoved` within 2 s. Requires the `v4l2loopback` module, the disposable
//! CI runner's opt-in, and GStreamer's `v4l2deviceprovider` (gst-plugins-good with
//! gudev — absent on desktops where discovery is PipeWire-mediated, which hides
//! loopback nodes), and read and write access to the node. When any is missing the
//! test skips with a printed reason, except in CI: there it fails, because the `rust`
//! job provides all of them.

#![cfg(feature = "gst")]

use gstreamer as gst;
use gstreamer::prelude::*;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cerastream_core::sources::{DeviceEvent, DeviceMonitor, DeviceRegistry, MonitorConfig};
use cerastream_testkit::skip;

const VIDEO_NR: u32 = 33;
const NODE: &str = "/dev/video33";
const CARD_LABEL: &str = "QA-Cam";
const BUDGET: Duration = Duration::from_secs(2);

fn may_change_modules(ci: Option<&str>, opt_in: Option<&str>) -> bool {
    ci == Some("true") && opt_in == Some("1")
}

#[test]
fn module_changes_require_both_ci_and_explicit_opt_in() {
    assert!(!may_change_modules(None, None));
    assert!(!may_change_modules(None, Some("1")));
    assert!(!may_change_modules(Some("false"), Some("1")));
    assert!(!may_change_modules(Some("true"), None));
    assert!(!may_change_modules(Some("true"), Some("0")));
    assert!(may_change_modules(Some("true"), Some("1")));
}

/// Run `modprobe` directly (root) or via `sudo -n` (passwordless). Returns
/// whether it succeeded without prompting.
fn modprobe(args: &[&str]) -> bool {
    if Command::new("modprobe")
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return true;
    }
    Command::new("sudo")
        .arg("-n")
        .arg("modprobe")
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn module_available() -> bool {
    Command::new("modinfo")
        .arg("v4l2loopback")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Make the node look like a camera for as long as the returned file is open.
///
/// GStreamer and the engine ignore a node that offers capture and output together,
/// which is what `exclusive_caps=0` gives. With `exclusive_caps=1` the node offers
/// output only, until a writer streams into it: then it offers capture only. One
/// `write` starts that stream, and closing the file ends it.
fn feed() -> io::Result<File> {
    let mut node = File::options().write(true).open(NODE)?;
    node.write_all(&[0; 640 * 480 * 4])?;
    Ok(node)
}

/// Everything that decides whether GStreamer lists the node, for a failure message.
fn node_report(fed: &io::Result<File>, listed: &[String]) -> String {
    let sysfs = |file: &str| {
        fs::read_to_string(format!("/sys/class/video4linux/video{VIDEO_NR}/{file}"))
            .map(|text| text.trim().to_string())
    };
    let access =
        fs::metadata(NODE).map(|m| format!("mode {:o} uid {} gid {}", m.mode(), m.uid(), m.gid()));
    let open = File::options()
        .read(true)
        .write(true)
        .open(NODE)
        .map(|_| "ok");
    let writer = fed.as_ref().map(|_| "streaming");
    let udev = sysfs("dev").and_then(|dev| fs::read_to_string(format!("/run/udev/data/c{dev}")));
    format!(
        "{NODE}: {access:?}\n  open read-write: {open:?}\n  writer: {writer:?}\n  \
         v4l2loopback offers: {:?} (exclusive_caps {:?})\n  udev: {udev:?}\n  \
         v4l2deviceprovider lists: {listed:?}",
        sysfs("state"),
        fs::read_to_string("/sys/module/v4l2loopback/parameters/exclusive_caps"),
    )
}

fn matches_loopback(ev: &DeviceEvent) -> bool {
    let d = ev.device();
    d.path
        .as_deref()
        .is_some_and(|p| p.contains(&format!("video{VIDEO_NR}")))
        || d.id.contains(&format!("video{VIDEO_NR}"))
        || d.display_name.contains(CARD_LABEL)
}

fn wait_for(rx: &Receiver<DeviceEvent>, tag: &str, budget: Duration) -> Option<DeviceEvent> {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
            if ev.tag() == tag && matches_loopback(&ev) {
                return Some(ev);
            }
        }
    }
    None
}

#[test]
fn v4l2loopback_add_and_remove_detected_within_2s() {
    if !module_available() {
        skip!("sources_hotplug: v4l2loopback module not installed");
        return;
    }
    gst::init().expect("gst init");
    let Some(factory) = gst::DeviceProviderFactory::find("v4l2deviceprovider") else {
        skip!(
            "sources_hotplug: GStreamer 'v4l2deviceprovider' not installed; \
             hotplug registry logic is covered by the unit tests in sources/registry.rs"
        );
        return;
    };
    // Even clearing a stale instance would disconnect a developer's camera.
    if !may_change_modules(
        std::env::var("CI").ok().as_deref(),
        std::env::var("CERASTREAM_CI_HOTPLUG").ok().as_deref(),
    ) {
        skip!(
            "sources_hotplug: changing v4l2loopback requires a disposable CI runner \
             with CERASTREAM_CI_HOTPLUG=1"
        );
        return;
    }
    // Best-effort: clear any stale instance, then try to load ours.
    let _ = modprobe(&["-r", "v4l2loopback"]);
    let loaded = modprobe(&[
        "v4l2loopback",
        &format!("video_nr={VIDEO_NR}"),
        &format!("card_label={CARD_LABEL}"),
        "exclusive_caps=1",
    ]);
    if !loaded {
        skip!("sources_hotplug: cannot modprobe v4l2loopback (need root or passwordless sudo)");
        return;
    }
    // modprobe returns before udev has handled the new node. Only then does the node
    // have the `ID_V4L_VERSION` property the provider selects on, and its final mode.
    let _ = Command::new("udevadm")
        .args(["settle", "--timeout=10"])
        .status();
    let writer = feed();

    // The factory existing does not mean the device is observable: on PipeWire
    // desktops GstDeviceMonitor hides the v4l2 provider behind
    // pipewiredeviceprovider, and PipeWire does not re-expose loopback nodes.
    // Probe the RAW provider — if even it cannot see the loopback device, no
    // monitor built on it can, so skip; if it can and the registry still misses
    // it, that is a real bug and the assertions below must fail.
    let mut listed = Vec::new();
    let raw_sees_loopback = factory.get().is_some_and(|provider| {
        if let Err(error) = provider.start() {
            listed.push(format!("did not start: {error}"));
            return false;
        }
        let seen = provider.devices().iter().any(|d| {
            listed.push(format!("{} ({})", d.display_name(), d.device_class()));
            d.has_classes("Video/Source")
                && (d.display_name().contains(CARD_LABEL)
                    || d.properties().is_some_and(|p| {
                        p.get::<String>("device.path")
                            .is_ok_and(|path| path.contains(&format!("video{VIDEO_NR}")))
                    }))
        });
        provider.stop();
        seen
    });
    if !raw_sees_loopback {
        let report = node_report(&writer, &listed);
        drop(writer);
        let _ = modprobe(&["-r", "v4l2loopback"]);
        skip!("sources_hotplug: v4l2deviceprovider cannot observe the camera\n  {report}");
        return;
    }

    let (tx, rx) = mpsc::channel::<DeviceEvent>();
    let registry = Arc::new(Mutex::new(DeviceRegistry::with_debounce(
        Duration::from_millis(200),
        Arc::new(tx),
    )));
    let config = MonitorConfig {
        audio: false,
        poll_interval: Duration::from_millis(50),
        ..MonitorConfig::default()
    };
    let monitor = DeviceMonitor::start(Arc::clone(&registry), config).expect("start monitor");

    let added = wait_for(&rx, "device-added", BUDGET);
    assert!(
        added.is_some(),
        "expected DeviceAdded for /dev/video{VIDEO_NR} within {BUDGET:?}"
    );
    assert!(registry.lock().unwrap().list().iter().any(|d| d
        .path
        .as_deref()
        .is_some_and(|p| p.contains(&format!("video{VIDEO_NR}")))));

    // Yank it. The module cannot be unloaded while the writer holds the node.
    drop(writer);
    assert!(modprobe(&["-r", "v4l2loopback"]), "unload v4l2loopback");
    let removed = wait_for(&rx, "device-removed", BUDGET);
    assert!(
        removed.is_some(),
        "expected DeviceRemoved for /dev/video{VIDEO_NR} within {BUDGET:?}"
    );

    drop(monitor);
}
