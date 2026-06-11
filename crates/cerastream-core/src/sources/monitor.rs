//! The `GstDeviceMonitor` driver: turns live capture-device hotplug into
//! [`DeviceRegistry`] observations on a worker thread (no GLib main loop —
//! `docs/ARCHITECTURE.md` §5).
//!
//! Three findings from the Task 2 PoC are load-bearing here:
//!
//!   * **`set_show_all_devices(true)` is mandatory.** On a PipeWire host the
//!     `pipewiredeviceprovider` hides the native `v4l2deviceprovider`, so without
//!     it a v4l2 node (e.g. v4l2loopback) is invisible.
//!   * **De-duplicate by device path.** With show-all on, the same camera is
//!     enumerated by *both* providers — PipeWire keys it on `api.v4l2.path`,
//!     gudev on `device.path`. The id derives from that path (priority
//!     `device.path` → `api.v4l2.path` → `object.path`) so one camera is one
//!     entry. The provider `serial` differs between providers and is **not** the
//!     key.
//!   * **`devices()` seed vs bus re-announce.** `start()` returns the current set
//!     *and* re-announces it on the bus; the registry's de-dup + debounce
//!     collapse the re-announce to no event.
//!
//! The audio exclusion list mirrors CeraUI's
//! `apps/backend/src/modules/streaming/audio.ts`: onboard HDMI/DP/codec capture
//! cards that are never usable program inputs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use super::device::{CapsEntry, CapsSummary, DeviceKind, DiscoveredDevice, PlatformHints};
use super::registry::DeviceRegistry;

/// ALSA card ids that are never valid program inputs (onboard HDMI/DP/codec
/// capture). Mirrors CeraUI `streaming/audio.ts`; matched case-insensitively
/// against the device's `alsa.id` / card name.
pub const AUDIO_CARD_EXCLUDES: &[&str] = &[
    "tegrahda",
    "tegrasndt210ref",
    "rockchipdp0",
    "rockchiphdmi0",
    "rockchiphdmi1",
    "rockchiphdmi2",
    "rockchiphdmiind",
    "rockchipes8316",
];

/// What the monitor watches and how often it flushes the registry.
#[derive(Debug, Clone)]
pub struct MonitorConfig {
    pub video: bool,
    pub audio: bool,
    /// Lowercased ALSA card ids to drop (defaults to [`AUDIO_CARD_EXCLUDES`]).
    pub audio_excludes: Vec<String>,
    /// Bus poll / registry flush cadence.
    pub poll_interval: Duration,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            video: true,
            audio: true,
            audio_excludes: AUDIO_CARD_EXCLUDES
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
            poll_interval: Duration::from_millis(100),
        }
    }
}

impl MonitorConfig {
    fn is_excluded_audio(&self, card_ids: &[String]) -> bool {
        card_ids
            .iter()
            .any(|id| self.audio_excludes.contains(&id.to_ascii_lowercase()))
    }
}

/// A running device monitor. Owns the worker thread; stops it on drop.
pub struct DeviceMonitor {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    registry: Arc<Mutex<DeviceRegistry>>,
}

impl DeviceMonitor {
    /// Start watching, feeding `registry` from a worker thread. Blocks only until
    /// the monitor's filters are installed and `start()` succeeds.
    ///
    /// # Errors
    /// Returns the GStreamer error string if `gst::init` or `DeviceMonitor::start`
    /// fails (e.g. no device provider available).
    pub fn start(
        registry: Arc<Mutex<DeviceRegistry>>,
        config: MonitorConfig,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();

        let worker_reg = Arc::clone(&registry);
        let worker_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("cerastream-devmon".to_string())
            .spawn(move || match build_monitor(&config) {
                Ok(monitor) => {
                    let _ = init_tx.send(Ok(()));
                    run_loop(&monitor, &worker_reg, &config, &worker_stop);
                    monitor.stop();
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                }
            })
            .map_err(|e| format!("spawn device-monitor thread: {e}"))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                handle: Some(handle),
                registry,
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => Err("device-monitor thread exited before init".to_string()),
        }
    }

    /// The shared registry, for `list()` / `select()` from the caller's thread.
    #[must_use]
    pub fn registry(&self) -> &Arc<Mutex<DeviceRegistry>> {
        &self.registry
    }

    /// Signal the worker to stop and join it.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DeviceMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_monitor(config: &MonitorConfig) -> Result<gst::DeviceMonitor, String> {
    gst::init().map_err(|e| format!("gst init: {e}"))?;
    let monitor = gst::DeviceMonitor::new();
    // MANDATORY: reveal the gudev v4l2 provider PipeWire would otherwise hide.
    monitor.set_show_all_devices(true);
    if config.video {
        monitor.add_filter(Some("Video/Source"), None);
    }
    if config.audio {
        monitor.add_filter(Some("Audio/Source"), None);
    }
    monitor
        .start()
        .map_err(|e| format!("device monitor start: {e}"))?;
    Ok(monitor)
}

fn run_loop(
    monitor: &gst::DeviceMonitor,
    registry: &Arc<Mutex<DeviceRegistry>>,
    config: &MonitorConfig,
    stop: &AtomicBool,
) {
    // Seed the current set; the bus re-announces these, but de-dup + debounce
    // collapse the duplicate to no event.
    for device in monitor.devices() {
        if let Some(discovered) = to_discovered(&device, config) {
            registry
                .lock()
                .unwrap()
                .observe_added(discovered, Instant::now());
        }
    }

    let bus = monitor.bus();
    let timeout = gst::ClockTime::from_mseconds(config.poll_interval.as_millis() as u64);

    while !stop.load(Ordering::SeqCst) {
        if let Some(msg) = bus.timed_pop(Some(timeout)) {
            match msg.view() {
                gst::MessageView::DeviceAdded(m) => {
                    if let Some(discovered) = to_discovered(&m.device(), config) {
                        registry
                            .lock()
                            .unwrap()
                            .observe_added(discovered, Instant::now());
                    }
                }
                gst::MessageView::DeviceRemoved(m) => {
                    if let Some(id) = device_id(&m.device(), config) {
                        registry
                            .lock()
                            .unwrap()
                            .observe_removed(&id, Instant::now());
                    }
                }
                _ => {}
            }
        }
        registry.lock().unwrap().flush(Instant::now());
    }
}

/// Normalize a `GstDevice` into a [`DiscoveredDevice`], or `None` if it is not a
/// `Video/Source`/`Audio/Source` or is an excluded audio card.
fn to_discovered(device: &gst::Device, config: &MonitorConfig) -> Option<DiscoveredDevice> {
    let kind = device_kind(device)?;
    let props = device.properties();

    let card_ids = audio_card_ids(props.as_ref());
    if kind == DeviceKind::Audio && config.is_excluded_audio(&card_ids) {
        return None;
    }

    let path = device_path(props.as_ref());
    let object_path = prop_str(props.as_ref(), "object.path");
    let serial = device_serial(props.as_ref());
    let display_name = device.display_name().to_string();

    let id = path
        .clone()
        .or_else(|| object_path.clone())
        .or_else(|| serial.clone())
        .unwrap_or_else(|| display_name.clone());

    let caps_summary = device
        .caps()
        .map(|caps| CapsSummary::from_entries(&caps_to_entries(&caps)))
        .unwrap_or_default();

    Some(DiscoveredDevice {
        id,
        kind,
        display_name,
        path,
        serial,
        caps_summary,
        platform_hints: platform_hints(props.as_ref(), kind, object_path),
    })
}

/// The de-dup id only, for removal (avoids re-summarizing caps).
fn device_id(device: &gst::Device, _config: &MonitorConfig) -> Option<String> {
    let props = device.properties();
    let display_name = device.display_name().to_string();
    Some(
        device_path(props.as_ref())
            .or_else(|| prop_str(props.as_ref(), "object.path"))
            .or_else(|| device_serial(props.as_ref()))
            .unwrap_or(display_name),
    )
}

fn device_kind(device: &gst::Device) -> Option<DeviceKind> {
    let class = device.device_class().to_string();
    if class.contains("Audio") {
        Some(DeviceKind::Audio)
    } else if class.contains("Video") {
        Some(DeviceKind::Video)
    } else {
        None
    }
}

/// The cross-provider-stable device path: gudev `device.path`, else PipeWire
/// `api.v4l2.path` / `api.alsa.path`.
fn device_path(props: Option<&gst::Structure>) -> Option<String> {
    for key in ["device.path", "api.v4l2.path", "api.alsa.path"] {
        if let Some(v) = prop_str(props, key) {
            return Some(v);
        }
    }
    None
}

fn device_serial(props: Option<&gst::Structure>) -> Option<String> {
    for key in ["device.serial", "serial", "api.v4l2.cap.bus_info"] {
        if let Some(v) = prop_str(props, key) {
            return Some(v);
        }
    }
    None
}

/// Candidate ALSA card identifiers for exclusion matching.
fn audio_card_ids(props: Option<&gst::Structure>) -> Vec<String> {
    let mut ids = Vec::new();
    for key in ["alsa.id", "alsa.card_name", "api.alsa.card.name"] {
        if let Some(v) = prop_str(props, key) {
            ids.push(v);
        }
    }
    ids
}

fn platform_hints(
    props: Option<&gst::Structure>,
    kind: DeviceKind,
    object_path: Option<String>,
) -> PlatformHints {
    let driver_key = match kind {
        DeviceKind::Video => "api.v4l2.cap.driver",
        DeviceKind::Audio => "alsa.driver_name",
    };
    let bus_key = match kind {
        DeviceKind::Video => "api.v4l2.cap.bus_info",
        DeviceKind::Audio => "alsa.long_card_name",
    };
    PlatformHints {
        api: prop_str(props, "device.api"),
        driver: prop_str(props, driver_key),
        bus: prop_str(props, bus_key),
        vendor_id: prop_str(props, "device.vendor.id"),
        product_id: prop_str(props, "device.product.id"),
        object_path,
    }
}

fn prop_str(props: Option<&gst::Structure>, key: &str) -> Option<String> {
    props.and_then(|s| s.get::<String>(key).ok())
}

/// Probe a device's advertised `GstCaps` into a [`CapsSummary`] — the distinct
/// media types, resolutions, and frame rates it supports. This is the resolution
/// /framerate enumeration the registry attaches to each [`DiscoveredDevice`].
#[must_use]
pub fn summarize_caps(caps: &gst::Caps) -> CapsSummary {
    CapsSummary::from_entries(&caps_to_entries(caps))
}

/// Flatten a `GstCaps` into one [`CapsEntry`] per structure.
fn caps_to_entries(caps: &gst::Caps) -> Vec<CapsEntry> {
    caps.iter()
        .map(|s| CapsEntry {
            media_type: s.name().to_string(),
            width: structure_dim(s, "width"),
            height: structure_dim(s, "height"),
            framerates: structure_framerates(s),
        })
        .collect()
}

/// A fixed dimension, or the max of an `IntRange`.
fn structure_dim(s: &gst::StructureRef, key: &str) -> Option<u32> {
    if let Ok(v) = s.get::<i32>(key) {
        return u32::try_from(v).ok();
    }
    if let Ok(r) = s.get::<gst::IntRange<i32>>(key) {
        return u32::try_from(r.max()).ok();
    }
    None
}

/// All frame rates a structure advertises: a single fraction, a list/array of
/// fractions, or the bounds of a fraction range.
fn structure_framerates(s: &gst::StructureRef) -> Vec<String> {
    let Ok(value) = s.value("framerate") else {
        return Vec::new();
    };
    if let Ok(f) = value.get::<gst::Fraction>() {
        return vec![fraction(f)];
    }
    if let Ok(list) = value.get::<gst::List>() {
        return list
            .iter()
            .filter_map(|v| v.get::<gst::Fraction>().ok())
            .map(fraction)
            .collect();
    }
    if let Ok(array) = value.get::<gst::Array>() {
        return array
            .iter()
            .filter_map(|v| v.get::<gst::Fraction>().ok())
            .map(fraction)
            .collect();
    }
    if let Ok(range) = value.get::<gst::FractionRange>() {
        return vec![fraction(range.min()), fraction(range.max())];
    }
    Vec::new()
}

fn fraction(f: gst::Fraction) -> String {
    format!("{}/{}", f.numer(), f.denom())
}
