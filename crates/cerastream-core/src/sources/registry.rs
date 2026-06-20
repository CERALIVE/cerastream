//! The device registry: a debounced, de-duplicated view of the capture devices
//! a `GstDeviceMonitor` reports, driven entirely by observed add/remove signals.
//!
//! The registry is pure logic — no GStreamer. [`crate::sources::monitor`] feeds
//! it [`observe_added`](DeviceRegistry::observe_added) /
//! [`observe_removed`](DeviceRegistry::observe_removed) from bus messages and
//! calls [`flush`](DeviceRegistry::flush) on a timer; tests feed it directly
//! with a mocked bus. Time is injected as an [`Instant`] argument so debounce is
//! deterministic.
//!
//! Debounce model: every observation records the device's *intended* presence
//! with a timestamp. `flush` only commits an intent that has been stable for the
//! debounce window, then emits a [`DeviceEvent`] **only on a net state change**.
//! A burst (add→remove→add of the same device inside the window) therefore
//! collapses to a single net transition — no event churn, no duplicate adds.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::device::DiscoveredDevice;
use super::event::{DeviceEvent, EventSink};

/// The default debounce window. Long enough to swallow PipeWire/provider churn
/// and the initial-enumeration vs `device-added` overlap, short enough that a
/// real hotplug still surfaces well within the 2 s detection budget.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

/// A pending presence intent awaiting debounce.
struct Pending {
    present: bool,
    device: Option<DiscoveredDevice>,
    since: Instant,
}

/// A debounced, de-duplicated registry of discovered devices.
pub struct DeviceRegistry {
    committed: BTreeMap<String, DiscoveredDevice>,
    pending: BTreeMap<String, Pending>,
    selected: Option<String>,
    debounce: Duration,
    sink: Box<dyn EventSink>,
}

impl DeviceRegistry {
    /// A registry emitting through `sink` with the [`DEFAULT_DEBOUNCE`] window.
    #[must_use]
    pub fn new(sink: Box<dyn EventSink>) -> Self {
        Self::with_debounce(DEFAULT_DEBOUNCE, sink)
    }

    #[must_use]
    pub fn with_debounce(debounce: Duration, sink: Box<dyn EventSink>) -> Self {
        Self {
            committed: BTreeMap::new(),
            pending: BTreeMap::new(),
            selected: None,
            debounce,
            sink,
        }
    }

    /// Record that `device` is present as of `now`. De-duplicated by
    /// `device.id`, so the same node from two providers is one entry.
    pub fn observe_added(&mut self, device: DiscoveredDevice, now: Instant) {
        self.pending.insert(
            device.id.clone(),
            Pending {
                present: true,
                device: Some(device),
                since: now,
            },
        );
    }

    /// Record that the device keyed by `id` left as of `now`.
    pub fn observe_removed(&mut self, id: &str, now: Instant) {
        let device = self
            .pending
            .get(id)
            .and_then(|p| p.device.clone())
            .or_else(|| self.committed.get(id).cloned());
        self.pending.insert(
            id.to_string(),
            Pending {
                present: false,
                device,
                since: now,
            },
        );
    }

    /// Commit every pending intent stable for the debounce window, emitting one
    /// event per net state change. Returns the number of events emitted.
    pub fn flush(&mut self, now: Instant) -> usize {
        let ready: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.since) >= self.debounce)
            .map(|(k, _)| k.clone())
            .collect();

        let mut emitted = 0;
        for key in ready {
            let pending = self.pending.remove(&key).expect("key came from pending");
            let was_present = self.committed.contains_key(&key);

            match (pending.present, was_present) {
                (true, false) => {
                    if let Some(device) = pending.device {
                        self.committed.insert(key, device.clone());
                        self.sink.emit(DeviceEvent::DeviceAdded(device));
                        emitted += 1;
                    }
                }
                (true, true) => {
                    // Already present: a metadata refresh, not an add. Update the
                    // record in place; emit nothing.
                    if let Some(device) = pending.device {
                        self.committed.insert(key, device);
                    }
                }
                (false, true) => {
                    let device = self.committed.remove(&key).expect("was_present");
                    self.sink.emit(DeviceEvent::DeviceRemoved(device.clone()));
                    emitted += 1;
                    if self.selected.as_deref() == Some(key.as_str()) {
                        self.selected = None;
                        self.sink.emit(DeviceEvent::SourceLost(device));
                        emitted += 1;
                    }
                }
                (false, false) => {
                    // Debounced burst that cancelled itself: never committed,
                    // so there is nothing to remove and no event to emit.
                }
            }
        }
        emitted
    }

    /// The committed devices, ordered by `id`.
    #[must_use]
    pub fn list(&self) -> Vec<&DiscoveredDevice> {
        self.committed.values().collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.committed.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.committed.is_empty()
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&DiscoveredDevice> {
        self.committed.get(id)
    }

    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.committed.contains_key(id)
    }

    /// Mark a committed device as the selected/active source. Returns `false` if
    /// no committed device has that `id`. Selection drives [`DeviceEvent::SourceLost`]
    /// on removal; it is not a switching policy (Task 25 owns switching).
    pub fn select(&mut self, id: &str) -> bool {
        if self.committed.contains_key(id) {
            self.selected = Some(id.to_string());
            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    #[must_use]
    pub fn debounce_window(&self) -> Duration {
        self.debounce
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::device::{DeviceKind, DiscoveredDevice};
    use super::super::event::{CollectingSink, DeviceEvent};
    use super::*;

    const DB: Duration = Duration::from_millis(100);

    fn reg(sink: &CollectingSink) -> DeviceRegistry {
        DeviceRegistry::with_debounce(DB, Box::new(sink.clone()))
    }

    #[test]
    fn add_then_event_then_list_reflects_device() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        r.observe_added(DiscoveredDevice::video("Cam", "/dev/video0"), t0);
        // Before the window elapses, nothing is committed.
        assert_eq!(r.flush(t0), 0);
        assert!(r.list().is_empty());

        // After the window, one DeviceAdded and the list reflects it.
        let emitted = r.flush(t0 + DB);
        assert_eq!(emitted, 1);
        assert_eq!(sink.tags(), vec!["device-added"]);
        assert_eq!(r.list().len(), 1);
        assert_eq!(r.get("/dev/video0").unwrap().display_name, "Cam");
    }

    #[test]
    fn remove_then_event_then_list_drops_it() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        r.observe_added(DiscoveredDevice::video("Cam", "/dev/video0"), t0);
        r.flush(t0 + DB);
        assert_eq!(r.list().len(), 1);

        let t1 = t0 + DB;
        r.observe_removed("/dev/video0", t1);
        assert_eq!(r.flush(t1), 0, "not yet debounced");
        assert_eq!(r.list().len(), 1);

        let emitted = r.flush(t1 + DB);
        assert_eq!(emitted, 1);
        assert_eq!(sink.tags(), vec!["device-added", "device-removed"]);
        assert!(r.list().is_empty());
    }

    #[test]
    fn burst_add_remove_add_is_debounced_to_single_add() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();
        let dev = DiscoveredDevice::video("Cam", "/dev/video0");

        // A rapid flap entirely inside the debounce window.
        r.observe_added(dev.clone(), t0);
        r.observe_removed("/dev/video0", t0 + Duration::from_millis(5));
        r.observe_added(dev.clone(), t0 + Duration::from_millis(10));
        // A flush mid-burst must not commit anything (intent keeps moving).
        assert_eq!(r.flush(t0 + Duration::from_millis(12)), 0);

        let emitted = r.flush(t0 + Duration::from_millis(10) + DB);
        assert_eq!(emitted, 1, "net effect is a single add");
        assert_eq!(sink.tags(), vec!["device-added"]);
        assert_eq!(r.list().len(), 1);
    }

    #[test]
    fn burst_add_then_remove_nets_to_nothing() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();
        let dev = DiscoveredDevice::video("Cam", "/dev/video0");

        r.observe_added(dev, t0);
        r.observe_removed("/dev/video0", t0 + Duration::from_millis(5));

        let emitted = r.flush(t0 + Duration::from_millis(5) + DB);
        assert_eq!(emitted, 0, "added-then-removed device never surfaces");
        assert!(sink.events().is_empty());
        assert!(r.list().is_empty());
    }

    #[test]
    fn dedupe_by_id_collapses_two_providers() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        // Same physical node via PipeWire (id from api.v4l2.path) and gudev
        // (id from device.path) — both resolve to the same id.
        let pipewire = DiscoveredDevice::new(
            DeviceKind::Video,
            "RODE (PipeWire)",
            Some("/dev/video0".into()),
            None,
        );
        let gudev = DiscoveredDevice::new(
            DeviceKind::Video,
            "RODE (v4l2)",
            Some("/dev/video0".into()),
            None,
        );
        r.observe_added(pipewire, t0);
        r.observe_added(gudev, t0 + Duration::from_millis(1));

        let emitted = r.flush(t0 + Duration::from_millis(1) + DB);
        assert_eq!(emitted, 1, "one physical device, one add");
        assert_eq!(r.list().len(), 1);
    }

    #[test]
    fn yank_of_selected_device_emits_source_lost_without_panic() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        r.observe_added(DiscoveredDevice::video("Cam", "/dev/video33"), t0);
        r.flush(t0 + DB);
        assert!(r.select("/dev/video33"));
        assert_eq!(r.selected(), Some("/dev/video33"));

        // Device yanked while it is the selected source.
        let t1 = t0 + DB;
        r.observe_removed("/dev/video33", t1);
        let emitted = r.flush(t1 + DB);

        assert_eq!(emitted, 2);
        assert_eq!(
            sink.tags(),
            vec!["device-added", "device-removed", "source-lost"]
        );
        assert!(r.list().is_empty());
        assert_eq!(r.selected(), None, "selection cleared on loss");
        // The SourceLost carries the yanked device.
        let last = sink.events().pop().unwrap();
        assert!(matches!(last, DeviceEvent::SourceLost(d) if d.id == "/dev/video33"));
    }

    #[test]
    fn transient_flap_of_selected_device_does_not_lose_source() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        r.observe_added(DiscoveredDevice::video("Cam", "/dev/video0"), t0);
        r.flush(t0 + DB);
        r.select("/dev/video0");

        // A sub-window remove+re-add must not drop the selected source.
        let t1 = t0 + DB;
        r.observe_removed("/dev/video0", t1);
        r.observe_added(
            DiscoveredDevice::video("Cam", "/dev/video0"),
            t1 + Duration::from_millis(5),
        );
        let emitted = r.flush(t1 + Duration::from_millis(5) + DB);

        assert_eq!(emitted, 0, "transient flap is swallowed");
        assert_eq!(r.selected(), Some("/dev/video0"));
        assert_eq!(r.list().len(), 1);
    }

    #[test]
    fn select_unknown_device_is_rejected() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        assert!(!r.select("/dev/nonexistent"));
        assert_eq!(r.selected(), None);
    }
}
