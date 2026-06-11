//! v4l2loopback hotplug integration (the `gst` feature).
//!
//! Loads a `v4l2loopback` node, asserts the `GstDeviceMonitor`-driven registry
//! surfaces a `DeviceAdded` for it within 2 s, unloads it, and asserts a matching
//! `DeviceRemoved` within 2 s. Requires the `v4l2loopback` module and the
//! privilege to `modprobe` it; when either is missing the test **skips** with a
//! printed reason rather than failing (CI runners with the module run it for
//! real).

#![cfg(feature = "gst")]

use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cerastream_core::sources::{
    DeviceEvent, DeviceMonitor, DeviceRegistry, MonitorConfig,
};

const VIDEO_NR: u32 = 33;
const CARD_LABEL: &str = "QA-Cam";
const BUDGET: Duration = Duration::from_secs(2);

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

fn matches_loopback(ev: &DeviceEvent) -> bool {
    let d = ev.device();
    d.path.as_deref().is_some_and(|p| p.contains(&format!("video{VIDEO_NR}")))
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
        eprintln!("SKIP sources_hotplug: v4l2loopback module not installed");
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
        eprintln!(
            "SKIP sources_hotplug: cannot modprobe v4l2loopback (need root or passwordless sudo)"
        );
        return;
    }

    let (tx, rx) = mpsc::channel::<DeviceEvent>();
    let registry = Arc::new(Mutex::new(DeviceRegistry::with_debounce(
        Duration::from_millis(200),
        Box::new(tx),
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
    assert!(registry
        .lock()
        .unwrap()
        .list()
        .iter()
        .any(|d| d.path.as_deref().is_some_and(|p| p.contains(&format!("video{VIDEO_NR}")))));

    // Yank it.
    assert!(modprobe(&["-r", "v4l2loopback"]), "unload v4l2loopback");
    let removed = wait_for(&rx, "device-removed", BUDGET);
    assert!(
        removed.is_some(),
        "expected DeviceRemoved for /dev/video{VIDEO_NR} within {BUDGET:?}"
    );

    drop(monitor);
}
