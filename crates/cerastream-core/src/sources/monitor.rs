//! `GstDeviceMonitor` hotplug driver and device normalization.

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::config::AudioBackend;

#[path = "initial_enumeration.rs"]
mod initial_enumeration;
use self::initial_enumeration::InitialEnumeration;

use super::alsa_hotplug::{alsa_card_id_from_index, AlsaHotplug};
use super::device::{CapsEntry, CapsSummary, DeviceKind, DiscoveredDevice};
use super::event::EventSink;
use super::physical_group;
use super::props::{
    audio_card_ids, device_address, device_path, device_serial, is_pipewire_provider,
    pipewire_node_identity, pipewire_node_identity_with, platform_hints, str_prop,
};
use super::pw_identity::PipeWireNodeIdentity;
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
    /// Capture backend whose provider semantics govern audio projection/hotplug.
    pub audio_backend: AudioBackend,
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
            audio_backend: AudioBackend::Alsa,
            audio_excludes: AUDIO_CARD_EXCLUDES
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
            poll_interval: Duration::from_millis(100),
        }
    }
}

impl MonitorConfig {
    pub(super) fn is_excluded_audio(&self, card_ids: &[String]) -> bool {
        card_ids
            .iter()
            .any(|id| self.audio_excludes.contains(&id.to_ascii_lowercase()))
    }

    fn accepts_audio_provider(&self, props: Option<&gst::Structure>) -> bool {
        match self.audio_backend {
            AudioBackend::Alsa => true,
            AudioBackend::Pipewire => is_pipewire_provider(props),
        }
    }

    pub(super) fn uses_alsa_hotplug(&self) -> bool {
        self.audio && matches!(self.audio_backend, AudioBackend::Alsa)
    }
}

/// Bound for the initial enumeration barrier.
pub use initial_enumeration::INITIAL_ENUMERATION_BOUND;

type MonitorLoop<T> = fn(
    &T,
    &Mutex<DeviceRegistry>,
    &dyn EventSink,
    &MonitorConfig,
    &AtomicBool,
    &InitialEnumeration,
);

#[cfg(test)]
mod lifecycle_tests;

mod audio;
pub use audio::AudioDiscovery;

struct MonitorRequest {
    config: MonitorConfig,
    stop: Arc<AtomicBool>,
    startup: mpsc::SyncSender<Result<(), String>>,
    done: mpsc::Sender<()>,
    registry: Arc<Mutex<DeviceRegistry>>,
    initial: InitialEnumeration,
}

impl MonitorRequest {
    fn run<T>(
        self,
        build: impl FnOnce(&MonitorConfig) -> Result<T, String>,
        run: MonitorLoop<T>,
        release: impl FnOnce(T),
    ) {
        match build(&self.config) {
            Ok(monitor) => {
                if self.startup.send(Ok(())).is_ok() && !self.stop.load(Ordering::Acquire) {
                    let sink = lock_recover(&self.registry).sink_handle();
                    run(
                        &monitor,
                        &self.registry,
                        sink.as_ref(),
                        &self.config,
                        &self.stop,
                        &self.initial,
                    );
                }
                release(monitor);
            }
            Err(error) => {
                let _ = self.startup.send(Err(error));
            }
        }
        let _ = self.done.send(());
    }
}

/// The worker owns the native monitor through final release.
pub struct DeviceMonitor {
    stop: Arc<AtomicBool>,
    // Preserve Sync for readers of the registry and enumeration latch. Only
    // the exclusive owner takes the receipts; neither mutex waits on a peer.
    startup: Option<Mutex<mpsc::Receiver<Result<(), String>>>>,
    released: Option<Mutex<mpsc::Receiver<()>>>,
    registry: Arc<Mutex<DeviceRegistry>>,
    initial: InitialEnumeration,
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
        let deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
        let mut monitor = Self::spawn(registry, config)?;
        if let Err(error) = monitor.initialize_until(deadline) {
            let _ = monitor.stop_until(deadline);
            return Err(error);
        }
        Ok(monitor)
    }

    /// Start native initialization without authorizing registry writes yet.
    ///
    /// # Errors
    /// Returns an error if the worker could not be spawned.
    pub fn spawn(
        registry: Arc<Mutex<DeviceRegistry>>,
        config: MonitorConfig,
    ) -> Result<Self, String> {
        Self::spawn_with(registry, config, build_monitor, run_loop, |monitor| {
            monitor.native.stop();
        })
    }

    fn spawn_with<T: 'static>(
        registry: Arc<Mutex<DeviceRegistry>>,
        config: MonitorConfig,
        build: impl FnOnce(&MonitorConfig) -> Result<T, String> + Send + 'static,
        run: MonitorLoop<T>,
        release: impl FnOnce(T) + Send + 'static,
    ) -> Result<Self, String> {
        let (handle, request) = Self::request(registry, config);
        thread::Builder::new()
            .name("cerastream-devmon".to_string())
            .spawn(move || request.run(build, run, release))
            .map_err(|e| format!("spawn device-monitor thread: {e}"))?;
        Ok(handle)
    }

    fn request(
        registry: Arc<Mutex<DeviceRegistry>>,
        config: MonitorConfig,
    ) -> (Self, MonitorRequest) {
        let stop = Arc::new(AtomicBool::new(false));
        // Rendezvous: a worker arriving after timeout cannot enter run_loop.
        let (init_tx, startup) = mpsc::sync_channel(0);
        let (done, released) = mpsc::channel();
        let initial = InitialEnumeration::new();

        let request = MonitorRequest {
            config,
            stop: Arc::clone(&stop),
            startup: init_tx,
            done,
            registry: Arc::clone(&registry),
            initial: initial.clone(),
        };
        let handle = Self {
            stop,
            startup: Some(Mutex::new(startup)),
            released: Some(Mutex::new(released)),
            registry,
            initial,
        };
        (handle, request)
    }

    /// Authorize discovery once, within the caller's remaining launch budget.
    ///
    /// # Errors
    /// Fails on timeout, worker failure or a repeated initialization attempt.
    pub fn initialize_until(&mut self, deadline: Instant) -> Result<(), String> {
        let startup = self
            .startup
            .take()
            .ok_or("device-monitor startup consumed")?
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or("device-monitor startup timed out")?;
        startup
            .recv_timeout(remaining)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => "device-monitor startup timed out",
                mpsc::RecvTimeoutError::Disconnected => "device-monitor thread exited before init",
            })?
    }

    /// Wait for the initial enumeration, bounded so boot cannot hang.
    #[must_use]
    pub fn wait_initial_enumeration(&self, bound: Duration) -> bool {
        self.initial.wait(bound)
    }

    /// Nonblocking readiness check, including a seed that settled after the startup wait.
    #[must_use]
    pub fn initial_enumeration_settled(&self) -> bool {
        self.initial.is_settled()
    }

    /// The shared registry, for `list()` / `select()` from the caller's thread.
    #[must_use]
    pub fn registry(&self) -> &Arc<Mutex<DeviceRegistry>> {
        &self.registry
    }

    /// Retain this handle on timeout and retry before admitting another worker.
    ///
    /// # Errors
    /// Timeout leaves the receipt pending. Disconnection is not proof of release.
    pub fn stop_until(&mut self, deadline: Instant) -> Result<(), mpsc::RecvTimeoutError> {
        self.stop.store(true, Ordering::Release);
        self.startup = None;
        if let Some(released) = &mut self.released {
            let released = released.get_mut().unwrap_or_else(PoisonError::into_inner);
            let remaining = deadline.saturating_duration_since(Instant::now());
            released.recv_timeout(remaining)?;
            self.released = None;
        }
        Ok(())
    }

    /// Signal shutdown and give the native worker a bounded release window.
    pub fn stop(&mut self) {
        let _ = self.stop_until(Instant::now() + INITIAL_ENUMERATION_BOUND);
    }
}

impl Drop for DeviceMonitor {
    fn drop(&mut self) {
        if !self.stop.load(Ordering::Acquire) {
            self.stop();
        }
    }
}

struct NativeMonitor {
    native: gst::DeviceMonitor,
    live: Option<audio::Snapshot>,
}

fn build_monitor(config: &MonitorConfig) -> Result<NativeMonitor, String> {
    gst::init().map_err(|e| format!("gst init: {e}"))?;
    let monitor = gst::DeviceMonitor::new();
    monitor.set_show_all_devices(true);
    let mut matching = false;
    if config.video {
        matching |= monitor.add_filter(Some("Video/Source"), None).is_some();
    }
    if config.audio {
        matching |= monitor.add_filter(Some("Audio/Source"), None).is_some();
    }
    if !matching {
        return Err("no device provider matches the configured filters".into());
    }
    monitor
        .start()
        .map_err(|e| format!("device monitor start: {e}"))?;
    Ok(NativeMonitor {
        native: monitor,
        live: None,
    })
}

/// Lock the registry, recovering the guard if the mutex was poisoned by a panic
/// elsewhere. A poisoned registry must not take device discovery (and the
/// hotplug-driven `list-devices` path) down with it.
pub(super) fn lock_recover(registry: &Mutex<DeviceRegistry>) -> MutexGuard<'_, DeviceRegistry> {
    registry.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Run a `GstDevice` → registry-value conversion under `catch_unwind`. The
/// conversions read GLib properties on the monitor thread; a panic there must
/// not unwind out of the thread (killing hotplug) or — were it to happen while a
/// lock is held — poison the registry. A caught panic is logged and skips that
/// one device.
pub(super) fn convert_guarded<T>(label: &str, convert: impl FnOnce() -> Option<T>) -> Option<T> {
    match panic::catch_unwind(AssertUnwindSafe(convert)) {
        Ok(value) => value,
        Err(_) => {
            crate::jlog!(
                Error,
                "cerastream-devmon: {label} panicked while normalizing a device; \
                 skipping it (registry intact)"
            );
            None
        }
    }
}

fn run_loop(
    monitor: &NativeMonitor,
    registry: &Mutex<DeviceRegistry>,
    sink: &dyn EventSink,
    config: &MonitorConfig,
    stop: &AtomicBool,
    initial: &InitialEnumeration,
) {
    for device in monitor.native.devices() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        if let Some(discovered) =
            convert_guarded("to_discovered", || to_discovered(&device, config))
        {
            if let Some(live) = &monitor.live {
                if !live.contains(&discovered) {
                    continue;
                }
            }
            let mut registry = lock_recover(registry);
            if stop.load(Ordering::Acquire) {
                return;
            }
            registry.observe_added(discovered, Instant::now());
        }
    }
    let seed_settles_at = initial.seed_settles_at(lock_recover(registry).debounce());

    let bus = monitor.native.bus();
    let timeout = gst::ClockTime::from_mseconds(config.poll_interval.as_millis() as u64);
    let mut alsa = AlsaHotplug::new();

    while !stop.load(Ordering::SeqCst) {
        if let Some(msg) = bus.timed_pop(Some(timeout)) {
            match msg.view() {
                gst::MessageView::DeviceAdded(m) => {
                    if let Some(discovered) =
                        convert_guarded("to_discovered", || to_discovered(&m.device(), config))
                    {
                        let mut registry = lock_recover(registry);
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        registry.observe_added(discovered, Instant::now());
                    }
                }
                gst::MessageView::DeviceRemoved(m) => {
                    if let Some(device) =
                        convert_guarded("device_id", || removal_identity(&m.device(), config))
                    {
                        let mut registry = lock_recover(registry);
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let id = device
                            .node_address
                            .as_deref()
                            .and_then(|address| registry.pipewire_registry_id(address))
                            .or(device.fallback_id);
                        if let Some(id) = id {
                            registry.observe_removed(&id, Instant::now());
                        }
                    }
                }
                _ => {}
            }
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        let alsa_settled = alsa.poll(registry, config, Instant::now());
        let now = Instant::now();
        publish_ready(registry, sink, config, now, stop);
        if now >= seed_settles_at && alsa_settled {
            initial.raise();
        }
    }
}

/// Each kind has one publisher: this monitor commits only the kinds it observes.
fn publish_ready(
    registry: &Mutex<DeviceRegistry>,
    sink: &dyn EventSink,
    config: &MonitorConfig,
    now: Instant,
    stop: &AtomicBool,
) {
    let mut guard = lock_recover(registry);
    if stop.load(Ordering::Acquire) {
        return;
    }
    let events = guard.flush_collect_matching(now, |kind| match kind {
        DeviceKind::Video => config.video,
        DeviceKind::Audio => config.audio,
    });
    drop(guard);
    for event in events {
        sink.emit(event);
    }
}

/// Normalize a `GstDevice` into a [`DiscoveredDevice`], or `None` if it is not a
/// `Video/Source`/`Audio/Source` or is an excluded audio card.
pub(super) fn to_discovered(
    device: &gst::Device,
    config: &MonitorConfig,
) -> Option<DiscoveredDevice> {
    to_discovered_with(device, config, alsa_card_id_from_index)
}

fn to_discovered_with(
    device: &gst::Device,
    config: &MonitorConfig,
    card_id_from_index: impl FnOnce(&str) -> Option<String>,
) -> Option<DiscoveredDevice> {
    let kind = device_kind(device)?;
    let props = device.properties();
    if match kind {
        DeviceKind::Video => !config.video,
        DeviceKind::Audio => !config.audio || !config.accepts_audio_provider(props.as_ref()),
    } {
        return None;
    }

    let pipewire_node = pipewire_node_identity_with(props.as_ref(), card_id_from_index);
    let card_ids = audio_card_ids(props.as_ref(), pipewire_node.as_ref());
    if kind == DeviceKind::Audio && config.is_excluded_audio(&card_ids) {
        return None;
    }
    let alsa_card_id = if kind == DeviceKind::Audio {
        card_ids.iter().find(|id| !id.is_empty()).cloned()
    } else {
        None
    };

    let path = pipewire_node
        .as_ref()
        .and_then(|node| node.persisted_device())
        .or_else(|| device_path(props.as_ref()));
    let object_path = str_prop(props.as_ref(), "object.path");
    let serial = device_serial(props.as_ref());
    let display_name = device.display_name().to_string();

    let id = if kind == DeviceKind::Audio {
        alsa_card_id.as_ref().map(|card| format!("hw:CARD={card}"))
    } else {
        None
    }
    .or_else(|| path.clone())
    // A card-less PipeWire node has no card key and no filesystem path, so its
    // own address is the only id that is also a valid capture selection — an
    // `object.path` id would name the node without being able to open it.
    .or_else(|| node_address(pipewire_node.as_ref()))
    .or_else(|| object_path.clone())
    .or_else(|| serial.clone())
    .unwrap_or_else(|| display_name.clone());

    // The physical group is resolved HERE, while the sysfs class entry still
    // exists — never at projection time (see `attach_physical_identity`).
    let mut row = DiscoveredDevice {
        id,
        kind,
        display_name,
        path,
        serial,
        caps_summary: CapsSummary::default(),
        caps_entries: Vec::new(),
        caps_details: Default::default(),
        dv_timings: None,
        platform_hints: platform_hints(props.as_ref(), kind, object_path),
        alsa_card_id,
        physical_group_id: None,
        hardware_serial: None,
        portable_serial: None,
        usb_attachment: None,
        device_address: device_address(props.as_ref()),
        pipewire_node,
    };
    if let Some(caps) = device.caps() {
        row = row.with_probed_caps(&caps);
    }
    Some(physical_group::attach_physical_identity(row))
}

/// The de-dup id only, for removal (avoids re-summarizing caps).
fn device_id(device: &gst::Device, config: &MonitorConfig) -> Option<String> {
    let props = device.properties();
    let display_name = device.display_name().to_string();
    let kind = device_kind(device)?;
    if match kind {
        DeviceKind::Video => !config.video,
        DeviceKind::Audio => !config.audio || !config.accepts_audio_provider(props.as_ref()),
    } {
        return None;
    }
    let pipewire_node = pipewire_node_identity(props.as_ref());
    let card_id = (kind == DeviceKind::Audio)
        .then(|| audio_card_ids(props.as_ref(), pipewire_node.as_ref()))
        .and_then(|ids| ids.into_iter().find(|id| !id.is_empty()));
    let pipewire_path = pipewire_node
        .as_ref()
        .and_then(|node| node.persisted_device());
    Some(
        card_id
            .map(|card| format!("hw:CARD={card}"))
            .or(pipewire_path)
            .or_else(|| device_path(props.as_ref()))
            .or_else(|| node_address(pipewire_node.as_ref()))
            .or_else(|| str_prop(props.as_ref(), "object.path"))
            .or_else(|| device_serial(props.as_ref()))
            .unwrap_or(display_name),
    )
}

struct RemovalIdentity {
    node_address: Option<String>,
    fallback_id: Option<String>,
}

fn removal_identity(device: &gst::Device, config: &MonitorConfig) -> Option<RemovalIdentity> {
    let props = device.properties();
    let kind = device_kind(device)?;
    if match kind {
        DeviceKind::Video => !config.video,
        DeviceKind::Audio => !config.audio || !config.accepts_audio_provider(props.as_ref()),
    } {
        return None;
    }
    let node_address = pipewire_node_identity(props.as_ref())
        .as_ref()
        .and_then(PipeWireNodeIdentity::node_address)
        .map(str::to_string);
    Some(RemovalIdentity {
        node_address,
        fallback_id: device_id(device, config),
    })
}

/// The removal and add id chains must agree element for element, or a node the
/// monitor committed can never be evicted.
fn node_address(node: Option<&PipeWireNodeIdentity>) -> Option<String> {
    node.and_then(PipeWireNodeIdentity::node_address)
        .map(str::to_string)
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

/// Probe a device's advertised `GstCaps` into a [`CapsSummary`] — the distinct
/// media types, resolutions, and frame rates it supports. This is the resolution
/// /framerate enumeration the registry attaches to each [`DiscoveredDevice`].
#[must_use]
pub fn summarize_caps(caps: &gst::Caps) -> CapsSummary {
    CapsSummary::from_entries(&caps_to_entries(caps))
}

impl DiscoveredDevice {
    /// Keep the original scalar entries for live capture and inventory. Idle
    /// negotiation also needs the list members and the distinction between
    /// a continuous range and two discrete rates.
    #[must_use]
    pub fn with_probed_caps(self, caps: &gst::Caps) -> Self {
        let mut row = self.with_caps_entries(caps_to_entries(caps));
        if row.kind == DeviceKind::Video {
            for (index, s) in caps.iter().enumerate() {
                let mut detail = super::device::CapsDetail::default();
                if let Ok(list) = s.get::<gst::List>("width") {
                    detail.widths = list
                        .iter()
                        .filter_map(|v| u32::try_from(v.get::<i32>().ok()?).ok())
                        .collect();
                }
                detail.rate_range = s.get::<gst::FractionRange>("framerate").is_ok();
                if detail.rate_range || !detail.widths.is_empty() {
                    row.caps_details.insert(index, detail);
                }
            }
        }
        row
    }
}

/// Flatten a `GstCaps` into one [`CapsEntry`] per structure.
pub fn caps_to_entries(caps: &gst::Caps) -> Vec<CapsEntry> {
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

#[cfg(test)]
mod fake_device {
    //! A `GstDevice` subclass carrying caller-supplied properties, so the real
    //! [`super::to_discovered`] conversion can be driven against the property
    //! structure a provider actually emits without the hardware that emits it.

    use gstreamer as gst;
    use gstreamer::glib;
    use gstreamer::prelude::*;

    mod imp {
        use gstreamer as gst;
        use gstreamer::glib;
        use gstreamer::subclass::prelude::*;

        #[derive(Default)]
        pub struct FakeDevice;

        #[glib::object_subclass]
        impl ObjectSubclass for FakeDevice {
            const NAME: &'static str = "CerastreamTestFakeDevice";
            type Type = super::FakeDevice;
            type ParentType = gst::Device;
        }

        impl ObjectImpl for FakeDevice {}
        impl GstObjectImpl for FakeDevice {}
        impl DeviceImpl for FakeDevice {}
    }

    glib::wrapper! {
        pub struct FakeDevice(ObjectSubclass<imp::FakeDevice>)
            @extends gst::Device, gst::Object;
    }

    impl FakeDevice {
        /// All four are construct-only on `GstDevice`, hence the object builder.
        pub fn build(
            display_name: &str,
            device_class: &str,
            caps: &gst::Caps,
            props: &gst::Structure,
        ) -> gst::Device {
            glib::Object::builder::<Self>()
                .property("display-name", display_name)
                .property("device-class", device_class)
                .property("caps", caps)
                .property("properties", props)
                .build()
                .upcast()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::event::CollectingSink;
    use super::super::naming::{device_transport, Transport};
    use super::fake_device::FakeDevice;
    use super::*;

    const DB: Duration = Duration::from_millis(100);

    fn registry() -> Arc<Mutex<DeviceRegistry>> {
        Arc::new(Mutex::new(DeviceRegistry::with_debounce(
            DB,
            Arc::new(CollectingSink::default()),
        )))
    }

    const AUDIO_PUBLISHER: &str = "audio-publisher";

    enum Step {
        Parked,
        Returned,
    }

    /// Holds the audio publisher's first event after its commit, until released.
    struct HeldAudioSink {
        seen: Mutex<Vec<super::super::event::DeviceEvent>>,
        gate: Mutex<Option<(mpsc::Sender<Step>, mpsc::Receiver<()>)>>,
    }

    impl EventSink for HeldAudioSink {
        fn emit(&self, event: super::super::event::DeviceEvent) {
            if std::thread::current().name() == Some(AUDIO_PUBLISHER) {
                let gate = self.gate.lock().unwrap().take();
                if let Some((step, release)) = gate {
                    step.send(Step::Parked).unwrap();
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            self.seen.lock().unwrap().push(event);
        }
    }

    #[test]
    fn video_events_reach_a_subscriber_in_the_order_they_were_committed() {
        use super::super::event::DeviceEvent;
        let mode = |width, height| {
            vec![CapsEntry::new("video/x-raw")
                .dims(width, height)
                .framerate("30/1")]
        };
        let first =
            DiscoveredDevice::video("Camera", "/dev/video0").with_caps_entries(mode(1280, 720));
        let refreshed = first.clone().with_caps_entries(mode(1920, 1080));
        for (case, next) in [("unplug", None), ("same-ID modes", Some(refreshed))] {
            let (step, steps) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let sink = Arc::new(HeldAudioSink {
                seen: Mutex::new(Vec::new()),
                gate: Mutex::new(Some((step.clone(), released))),
            });
            let registry = Arc::new(Mutex::new(DeviceRegistry::with_debounce(
                Duration::ZERO,
                sink.clone(),
            )));
            let now = Instant::now();
            lock_recover(&registry).observe_video(first.clone(), now);
            let audio = std::thread::Builder::new()
                .name(AUDIO_PUBLISHER.into())
                .spawn({
                    let (registry, sink) = (Arc::clone(&registry), Arc::clone(&sink));
                    move || {
                        let config = MonitorConfig {
                            video: false,
                            ..MonitorConfig::default()
                        };
                        publish_ready(
                            &registry,
                            sink.as_ref(),
                            &config,
                            now,
                            &AtomicBool::new(false),
                        );
                        let _ = step.send(Step::Returned);
                    }
                })
                .unwrap();
            assert!(
                matches!(
                    steps.recv_timeout(Duration::from_secs(5)),
                    Ok(Step::Parked | Step::Returned)
                ),
                "{case}: the audio publisher neither returned nor held an event"
            );
            match &next {
                None => lock_recover(&registry).observe_removed("/dev/video0", now),
                Some(row) => lock_recover(&registry).observe_video(row.clone(), now),
            }
            DeviceRegistry::flush_shared(&registry, now, DeviceKind::Video);
            let _ = release.send(());
            audio.join().unwrap();

            let mut shown = std::collections::BTreeMap::new();
            for event in sink.seen.lock().unwrap().drain(..) {
                match event {
                    DeviceEvent::DeviceAdded(row) => {
                        shown.insert(row.id.clone(), row);
                    }
                    DeviceEvent::DeviceRemoved(row) => {
                        shown.remove(&row.id);
                    }
                    DeviceEvent::SourceLost(_) => {}
                }
            }
            let listed: std::collections::BTreeMap<_, _> = lock_recover(&registry)
                .list()
                .into_iter()
                .map(|row| (row.id.clone(), row.clone()))
                .collect();
            assert_eq!(
                shown, listed,
                "{case}: a subscriber applying events by ID disagrees with list-devices"
            );
        }
    }

    /// The RK3588 SoC HDMI-RX node exactly as `v4l2deviceprovider` publishes it
    /// (values captured from `v4l2-ctl --info` + `udevadm info` on the board).
    fn soc_hdmirx_device() -> gst::Device {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("v4l2deviceprovider")
            .field("udev-probed", true)
            .field("device.bus_path", "platform-fdee0000.hdmirx-controller")
            .field(
                "sysfs.path",
                "/sys/devices/platform/fdee0000.hdmirx-controller/video4linux/video0",
            )
            .field("device.subsystem", "video4linux")
            .field("device.product.name", "rk_hdmirx")
            .field("device.capabilities", ":capture:")
            .field("device.api", "v4l2")
            .field("device.path", "/dev/video0")
            .field("v4l2.device.driver", "rk_hdmirx")
            .field("v4l2.device.card", "rk_hdmirx")
            .field("v4l2.device.bus_info", "fdee0000.hdmirx-controller")
            .field("v4l2.device.version", 394_099u32)
            .field("v4l2.device.capabilities", 0x8420_1000u32)
            .field("v4l2.device.device_caps", 0x0420_1000u32)
            .build();
        let caps = gst::Caps::builder("video/x-raw")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(60000, 1001))
            .build();
        FakeDevice::build("rk_hdmirx", "Video/Source", &caps, &props)
    }

    /// The USB-attached RØDE HDMI-to-USB-C dongle from the same board, same
    /// provider — the control against which the SoC port must not be confused.
    fn usb_dongle_device() -> gst::Device {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("v4l2deviceprovider")
            .field("udev-probed", true)
            .field("device.bus_path", "platform-xhci-hcd.17.auto-usb-0:1:1.0")
            .field("device.bus", "usb")
            .field("device.subsystem", "video4linux")
            .field("device.vendor.id", "19f7")
            .field("device.product.id", "0080")
            .field("device.product.name", "RØDE HDMI to USB-C: RØDE HDMI")
            .field("device.serial", "RØDE_RØDE_HDMI_to_USB-C_OC0001967")
            .field("device.api", "v4l2")
            .field("device.path", "/dev/video1")
            .field("v4l2.device.driver", "uvcvideo")
            .field("v4l2.device.card", "RØDE HDMI to USB-C: RØDE HDMI")
            .field("v4l2.device.bus_info", "usb-xhci-hcd.17.auto-1")
            .field("v4l2.device.version", 394_099u32)
            .field("v4l2.device.capabilities", 0x84a0_0001u32)
            .field("v4l2.device.device_caps", 0x0420_0001u32)
            .build();
        let caps = gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .build();
        FakeDevice::build(
            "RØDE HDMI to USB-C: RØDE HDMI",
            "Video/Source",
            &caps,
            &props,
        )
    }

    /// The DISCOVERY half of the HDMI-RX contract, which the classifier's own unit
    /// test cannot reach: it hand-builds `PlatformHints { driver: Some("rk_hdmirx") }`,
    /// so it stayed green for months while this conversion produced `driver: None`
    /// on every real board — the engine asked for PipeWire's `api.v4l2.cap.driver`
    /// while GStreamer's provider publishes `v4l2.device.driver`.
    #[test]
    fn v4l2_provider_props_populate_the_kernel_driver_hint() {
        let discovered = to_discovered(&soc_hdmirx_device(), &MonitorConfig::default())
            .expect("the SoC HDMI-RX node normalizes");

        assert_eq!(discovered.id, "/dev/video0");
        assert_eq!(
            discovered.platform_hints.driver.as_deref(),
            Some("rk_hdmirx"),
            "the driver hint the HDMI classification keys on MUST survive discovery"
        );
        assert_eq!(
            discovered.platform_hints.bus.as_deref(),
            Some("fdee0000.hdmirx-controller")
        );
        assert_eq!(discovered.platform_hints.api.as_deref(), Some("v4l2"));
        assert_eq!(
            device_transport(&discovered),
            Some(Transport::Hdmi),
            "the SoC HDMI-RX port is `hdmi`, never the `onboard` catch-all"
        );
    }

    /// Same root cause, other device: with no driver/bus hint every USB capture
    /// fell through `marker_is_usb` into the same `Onboard` catch-all.
    #[test]
    fn v4l2_provider_props_mark_a_usb_dongle_as_usb() {
        let discovered = to_discovered(&usb_dongle_device(), &MonitorConfig::default())
            .expect("the USB dongle normalizes");

        assert_eq!(
            discovered.platform_hints.driver.as_deref(),
            Some("uvcvideo")
        );
        assert_eq!(
            discovered.platform_hints.bus.as_deref(),
            Some("usb-xhci-hcd.17.auto-1")
        );
        assert_eq!(device_transport(&discovered), Some(Transport::Usb));
        assert_eq!(
            discovered.platform_hints.vendor_id.as_deref(),
            Some("19f7"),
            "udev ids ride the same props structure and must keep resolving"
        );
    }

    /// The PipeWire namespace stays a working fallback: a host where
    /// `pipewiredeviceprovider` surfaces the node publishes `api.v4l2.cap.*` and
    /// no `v4l2.device.*` at all.
    #[test]
    fn pipewire_namespace_remains_a_driver_hint_fallback() {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("pipewire-proplist")
            .field("device.api", "v4l2")
            .field("api.v4l2.path", "/dev/video0")
            .field("api.v4l2.cap.driver", "rk_hdmirx")
            .field("api.v4l2.cap.card", "rk_hdmirx")
            .field("api.v4l2.cap.bus_info", "fdee0000.hdmirx-controller")
            .build();
        let caps = gst::Caps::builder("video/x-raw")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .build();
        let device = FakeDevice::build("rk_hdmirx", "Video/Source", &caps, &props);

        let discovered = to_discovered(&device, &MonitorConfig::default())
            .expect("the PipeWire node normalizes");
        assert_eq!(
            discovered.platform_hints.driver.as_deref(),
            Some("rk_hdmirx")
        );
        assert_eq!(device_transport(&discovered), Some(Transport::Hdmi));
    }

    fn alsa_provider_audio_device() -> gst::Device {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("alsa-proplist")
            .field("device.api", "alsa")
            .field("alsa.id", "DJIPocket3")
            .field("alsa.card_name", "DJI Pocket 3")
            .field("alsa.driver_name", "snd_usb_audio")
            .build();
        FakeDevice::build(
            "DJI Pocket 3",
            "Audio/Source",
            &gst::Caps::builder("audio/x-raw").build(),
            &props,
        )
    }

    fn pipewire_provider_audio_device() -> gst::Device {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("pipewire-proplist")
            .field("device.api", "alsa")
            .field("alsa.id", "DJIPocket3 USB Audio PCM")
            .field("alsa.card_name", "DJIPocket3")
            .field("api.alsa.pcm.card", "5")
            .field("node.name", "alsa_input.usb-DJI_Pocket3.analog-stereo")
            .field("object.serial", "71")
            .build();
        FakeDevice::build(
            "DJI Pocket 3 Analog Stereo",
            "Audio/Source",
            &gst::Caps::builder("audio/x-raw").build(),
            &props,
        )
    }

    /// A Bluetooth microphone reaches the graph as an ordinary PipeWire node: a
    /// `node.name` and an `object.serial`, no ALSA card properties, no path.
    fn card_less_pipewire_audio_device() -> gst::Device {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("pipewire-proplist")
            .field("device.api", "bluez5")
            .field(
                "node.name",
                "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit",
            )
            .field("object.serial", "104")
            .field("object.path", "bluez5:input:AA:BB:CC:DD:EE:FF:1")
            .field("api.bluez5.address", "AA:BB:CC:DD:EE:FF")
            .build();
        FakeDevice::build(
            "Studio Headset",
            "Audio/Source",
            &gst::Caps::builder("audio/x-raw").build(),
            &props,
        )
    }

    /// The id must be a string the engine can also OPEN. `object.path` names the
    /// node without being a `target-object`, so it cannot be the id a persisted
    /// selection round-trips through.
    #[test]
    fn a_card_less_pipewire_node_is_identified_by_its_own_address() {
        let config = MonitorConfig {
            video: false,
            audio_backend: AudioBackend::Pipewire,
            ..MonitorConfig::default()
        };
        let device = card_less_pipewire_audio_device();

        let discovered = to_discovered(&device, &config).expect("the node is accepted");

        assert_eq!(
            discovered.id, "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit",
            "a card-less node is addressed by node.name, never object.path"
        );
        assert_eq!(discovered.alsa_card_id, None);
        assert_eq!(discovered.path, None);
        assert_eq!(
            device_id(&device, &config).as_deref(),
            Some(discovered.id.as_str()),
            "removal must resolve the id the add committed"
        );
    }

    /// The address is READ, never interpreted. A node that publishes one carries
    /// it, a node that does not reports nothing, and NO other field moves either
    /// way — the engine draws no conclusion from an address being present.
    #[test]
    fn a_node_that_advertises_a_device_address_carries_it_verbatim() {
        let config = MonitorConfig {
            video: false,
            audio_backend: AudioBackend::Pipewire,
            ..MonitorConfig::default()
        };

        let addressed = to_discovered(&card_less_pipewire_audio_device(), &config)
            .expect("the node is accepted");
        assert_eq!(
            addressed.device_address.as_deref(),
            Some("AA:BB:CC:DD:EE:FF"),
            "the advertised address reaches the record unparsed"
        );
        assert_eq!(
            addressed.id, "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit",
            "carrying an address changes no identity decision"
        );

        let unaddressed = to_discovered(&pipewire_provider_audio_device(), &config)
            .expect("the card-backed node is accepted");
        assert_eq!(
            unaddressed.device_address, None,
            "a node whose provider publishes no address reports none"
        );
    }

    #[test]
    fn a_card_less_node_resolves_its_own_selection_through_the_registry() {
        let config = MonitorConfig {
            video: false,
            audio_backend: AudioBackend::Pipewire,
            ..MonitorConfig::default()
        };
        let now = Instant::now();
        let mut registry =
            DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(CollectingSink::default()));
        for device in [
            card_less_pipewire_audio_device(),
            pipewire_provider_audio_device(),
        ] {
            registry.observe_added(to_discovered(&device, &config).expect("accepted"), now);
        }
        registry.flush(now);

        assert_eq!(
            registry
                .pipewire_target("bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit")
                .as_deref(),
            Some("bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit")
        );
        assert_eq!(
            registry.pipewire_target("hw:CARD=DJIPocket3").as_deref(),
            Some("alsa_input.usb-DJI_Pocket3.analog-stereo"),
            "the ALSA-backed card still resolves to its own node"
        );
        assert_eq!(
            registry.pipewire_target("hw:CARD=absent"),
            None,
            "an unknown card never falls through to the card-less node"
        );
    }

    /// `card_5` is the card id the kernel has under the number the PipeWire node names.
    fn dual_provider_projection(backend: AudioBackend, card_5: Option<&str>) -> (usize, usize) {
        let config = MonitorConfig {
            video: false,
            audio_backend: backend,
            ..MonitorConfig::default()
        };
        let devices = [
            alsa_provider_audio_device(),
            pipewire_provider_audio_device(),
        ];
        let discovered: Vec<_> = devices
            .iter()
            .filter_map(|device| {
                to_discovered_with(device, &config, |index| {
                    card_5.filter(|_| index == "5").map(str::to_string)
                })
            })
            .collect();
        let accepted = discovered.len();
        let sink = Arc::new(CollectingSink::default());
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, sink);
        let now = Instant::now();
        for device in discovered {
            registry.observe_added(device, now);
        }
        registry.flush(now);
        (accepted, registry.len())
    }

    #[test]
    fn one_physical_audio_device_projects_once_per_backend_with_dual_providers() {
        // Without a kernel record the node's own card name still links the two.
        for card_5 in [Some("DJIPocket3"), None] {
            let alsa = dual_provider_projection(AudioBackend::Alsa, card_5);
            let pipewire = dual_provider_projection(AudioBackend::Pipewire, card_5);

            assert_eq!(
                alsa,
                (2, 1),
                "{card_5:?}: ALSA keeps all providers, then de-duplicates"
            );
            assert_eq!(
                pipewire,
                (1, 1),
                "{card_5:?}: PipeWire accepts only its provider's node and projects it once"
            );
        }
    }

    #[test]
    fn pipewire_provider_add_remove_drives_the_existing_registry_path() {
        let config = MonitorConfig {
            video: false,
            audio_backend: AudioBackend::Pipewire,
            ..MonitorConfig::default()
        };
        let device = pipewire_provider_audio_device();
        let now = Instant::now();
        let mut registry =
            DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(CollectingSink::default()));

        let added = to_discovered(&device, &config).expect("PipeWire node is accepted");
        let id = device_id(&device, &config).expect("removal resolves the same id");
        assert_eq!(added.id, id);
        registry.observe_added(added, now);
        registry.flush(now);
        assert_eq!(registry.len(), 1);

        registry.observe_removed(&id, now);
        registry.flush(now);
        assert!(registry.is_empty());
    }

    #[test]
    fn procfs_reconciliation_is_an_alsa_only_rollback_hatch() {
        assert!(MonitorConfig::default().uses_alsa_hotplug());
        assert!(!MonitorConfig {
            audio_backend: AudioBackend::Pipewire,
            ..MonitorConfig::default()
        }
        .uses_alsa_hotplug());
    }

    /// The caps the SoC HDMI-RX actually advertises are v4l2 RANGES, which
    /// GStreamer flattens to the range bounds. Discovery must carry them through
    /// untouched — coercing them to usable mode rungs is the consumer's problem,
    /// not the monitor's.
    #[test]
    fn range_caps_from_the_soc_port_survive_discovery_unflattened() {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("v4l2deviceprovider")
            .field("device.api", "v4l2")
            .field("device.path", "/dev/video0")
            .field("v4l2.device.driver", "rk_hdmirx")
            .build();
        let caps = gst::Caps::builder("video/x-raw")
            .field("width", gst::IntRange::new(32, 32768))
            .field("height", gst::IntRange::new(32, 32768))
            .field(
                "framerate",
                gst::FractionRange::new(gst::Fraction::new(0, 1), gst::Fraction::new(i32::MAX, 1)),
            )
            .build();
        let device = FakeDevice::build("rk_hdmirx", "Video/Source", &caps, &props);

        let discovered = to_discovered(&device, &MonitorConfig::default()).expect("normalizes");
        assert_eq!(
            discovered.platform_hints.driver.as_deref(),
            Some("rk_hdmirx"),
            "range caps must not disturb the driver hint"
        );
        assert_eq!(discovered.caps_summary.resolutions, vec![(32768, 32768)]);
        assert_eq!(
            discovered.caps_summary.framerates,
            vec!["2147483647/1", "0/1"]
        );
    }

    #[test]
    fn panicking_conversion_is_caught_and_registry_stays_usable() {
        let registry = registry();

        let converted = convert_guarded("to_discovered", || -> Option<DiscoveredDevice> {
            panic!("simulated GLib property-read panic");
        });
        assert!(
            converted.is_none(),
            "the panic is swallowed, no device built"
        );

        // The conversion panicked but never touched the registry, so the mutex is
        // not poisoned: a real observation still commits and `list()` reflects it
        // — i.e. the monitor thread and the `list-devices` path keep working.
        {
            let mut reg = lock_recover(&registry);
            let now = Instant::now();
            reg.observe_added(DiscoveredDevice::video("Cam", "/dev/video0"), now);
            reg.flush(now + DB);
        }
        let reg = lock_recover(&registry);
        assert_eq!(reg.list().len(), 1);
        assert_eq!(reg.get("/dev/video0").unwrap().display_name, "Cam");
    }

    #[test]
    fn settled_latch_blocks_until_raised_then_stays_raised() {
        assert!(
            !InitialEnumeration::new().wait(Duration::from_millis(50)),
            "an unsettled enumeration must report the bound as expired, not settle early"
        );
        let initial = InitialEnumeration::new();
        assert!(!initial.wait(Duration::from_millis(1)));
        initial.raise();
        assert!(
            initial.wait(Duration::from_millis(50)),
            "raised latch must report settled"
        );
        // Idempotent: a second raise (the monitor's shutdown path) must not wedge.
        initial.raise();
        assert!(
            initial.wait(Duration::ZERO),
            "latch must stay raised across repeat raises"
        );
    }

    #[test]
    fn lock_recover_recovers_a_poisoned_registry() {
        let registry = registry();

        // Poison the mutex: panic while a guard is held on another thread.
        let poisoner = Arc::clone(&registry);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the registry mutex");
        })
        .join();
        assert!(
            registry.lock().is_err(),
            "precondition: the mutex must actually be poisoned"
        );

        // A plain `.lock().unwrap()` would now propagate the poison and kill the
        // monitor thread; `lock_recover` hands back a working guard instead.
        {
            let mut reg = lock_recover(&registry);
            let now = Instant::now();
            reg.observe_added(DiscoveredDevice::video("Cam", "/dev/video9"), now);
            reg.flush(now + DB);
        }
        assert_eq!(lock_recover(&registry).list().len(), 1);
    }
}
