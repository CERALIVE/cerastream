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
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::alsa_pcm::AlsaPcmSpec;
use super::device::{DeviceKind, DiscoveredDevice};
use super::event::{DeviceEvent, EventSink};
use super::mode_ladders::carry_mode_ladders;
use super::physical_group::carry_physical_identity;
use super::pw_identity;

/// The default debounce window. Long enough to swallow PipeWire/provider churn
/// and the initial-enumeration vs `device-added` overlap, short enough that a
/// real hotplug still surfaces well within the 2 s detection budget.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

/// A pending presence intent awaiting debounce.
struct Pending {
    present: bool,
    video_refresh: bool,
    device: Option<DiscoveredDevice>,
    since: Instant,
}

/// A debounced, de-duplicated registry of discovered devices.
pub struct DeviceRegistry {
    audio_generation: u64,
    committed: BTreeMap<String, DiscoveredDevice>,
    pending: BTreeMap<String, Pending>,
    selected: Option<String>,
    debounce: Duration,
    sink: Arc<dyn EventSink>,
    changed: Arc<Condvar>,
}

impl DeviceRegistry {
    /// A registry emitting through `sink` with the [`DEFAULT_DEBOUNCE`] window.
    #[must_use]
    pub fn new(sink: Arc<dyn EventSink>) -> Self {
        Self::with_debounce(DEFAULT_DEBOUNCE, sink)
    }

    #[must_use]
    pub fn with_debounce(debounce: Duration, sink: Arc<dyn EventSink>) -> Self {
        Self {
            audio_generation: 0,
            committed: BTreeMap::new(),
            pending: BTreeMap::new(),
            selected: None,
            debounce,
            sink,
            changed: Arc::new(Condvar::new()),
        }
    }

    /// A clone of the event sink, so the device monitor can emit committed
    /// events *outside* its registry lock (see [`flush_collect`](Self::flush_collect)).
    #[must_use]
    pub(crate) fn sink_handle(&self) -> Arc<dyn EventSink> {
        Arc::clone(&self.sink)
    }

    /// Record that `device` is present as of `now`. De-duplicated by
    /// `device.id`, so the same node from two providers is one entry.
    pub fn observe_added(&mut self, device: DiscoveredDevice, now: Instant) {
        self.observe_present(device, now, false);
    }

    /// Video commits are upserts: changes to a committed row also refresh
    /// subscribers, without simulating an unplug of the selected source.
    pub fn observe_video(&mut self, device: DiscoveredDevice, now: Instant) {
        self.observe_present(device, now, true);
    }

    fn observe_present(&mut self, device: DiscoveredDevice, now: Instant, video_refresh: bool) {
        self.pending.insert(
            device.id.clone(),
            Pending {
                present: true,
                video_refresh,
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
                video_refresh: false,
                device,
                since: now,
            },
        );
    }

    /// Commit every pending intent stable for the debounce window, emitting one
    /// event per net state change through the sink. Returns the number of events
    /// emitted.
    ///
    /// This is the inline-emit variant. The device monitor instead drives
    /// [`flush_collect`](Self::flush_collect) so it can emit *outside* its lock.
    pub fn flush(&mut self, now: Instant) -> usize {
        let events = self.flush_collect(now);
        let emitted = events.len();
        for event in events {
            self.sink.emit(event);
        }
        emitted
    }

    /// Clear every pending and committed observation before a monitor bound to a
    /// different backend reseeds the registry. Emits removals for committed rows
    /// so subscribers never retain devices from the retired provider view.
    pub fn clear(&mut self) -> usize {
        self.audio_generation = self.audio_generation.wrapping_add(1);
        self.pending.clear();
        let selected = self.selected.take();
        let devices = std::mem::take(&mut self.committed);
        let mut events = Vec::with_capacity(devices.len() + usize::from(selected.is_some()));
        for (id, device) in devices {
            events.push(DeviceEvent::DeviceRemoved(device.clone()));
            if selected.as_deref() == Some(id.as_str()) {
                events.push(DeviceEvent::SourceLost(device));
            }
        }
        let emitted = events.len();
        for event in events {
            self.sink.emit(event);
        }
        emitted
    }

    /// Even an empty provider view can have an ALSA scan in flight.
    pub(super) fn audio_generation(&self) -> u64 {
        self.audio_generation
    }

    /// Retire the audio provider's view without dropping video discovery state.
    /// The caller emits outside the registry lock.
    fn clear_audio(&mut self) -> Vec<DeviceEvent> {
        self.audio_generation = self.audio_generation.wrapping_add(1);
        self.pending.retain(|id, pending| {
            pending
                .device
                .as_ref()
                .or_else(|| self.committed.get(id))
                .is_some_and(|device| device.kind != DeviceKind::Audio)
        });
        let mut events = Vec::new();
        self.committed.retain(|id, device| {
            if device.kind != DeviceKind::Audio {
                return true;
            }
            events.push(DeviceEvent::DeviceRemoved(device.clone()));
            if self.selected.as_deref() == Some(id.as_str()) {
                self.selected = None;
                events.push(DeviceEvent::SourceLost(device.clone()));
            }
            false
        });
        if !events.is_empty() {
            self.changed.notify_all();
        }
        events
    }

    pub fn clear_shared_audio(registry: &Mutex<Self>) {
        let (events, sink) = {
            let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            (registry.clear_audio(), registry.sink_handle())
        };
        for event in events {
            sink.emit(event);
        }
    }

    /// Commit and publish one kind outside the lock. Each kind has a single
    /// publisher, so its events leave in the order they were committed.
    pub fn flush_shared(registry: &Mutex<Self>, now: Instant, kind: DeviceKind) {
        let (events, sink) = {
            let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            (
                registry.flush_collect_matching(now, |owned| owned == kind),
                registry.sink_handle(),
            )
        };
        for event in events {
            sink.emit(event);
        }
    }

    /// IPC need not wait on a native read when the timing probe is quarantined.
    pub fn update_dv_timings(&mut self, id: &str, dv: super::dv_timings::DvProbe, now: Instant) {
        if let Some(pending) = self.pending.get_mut(id) {
            if pending.present {
                if let Some(row) = &mut pending.device {
                    row.dv_timings = Some(dv);
                }
            }
            return;
        }
        if let Some(mut row) = self.committed.get(id).cloned() {
            if row.dv_timings.as_ref() != Some(&dv) {
                row.dv_timings = Some(dv);
                self.observe_video(row, now);
            }
        }
    }

    /// Commit every pending intent stable for the debounce window and return the
    /// resulting events in order, **without** emitting them. Mutates committed
    /// state exactly as [`flush`](Self::flush) does; the caller is responsible
    /// for emitting the returned events. The monitor calls this under its
    /// registry lock, releases the lock, then emits — a slow or panicking sink
    /// can then neither stall device discovery nor poison the registry mutex.
    pub fn flush_collect(&mut self, now: Instant) -> Vec<DeviceEvent> {
        self.flush_collect_matching(now, |_| true)
    }

    /// [`flush_collect`](Self::flush_collect) for the kinds one publisher owns;
    /// another kind's intents wait for their own publisher.
    #[allow(
        clippy::expect_used,
        reason = "ready keys and was_present are snapshots of these maps in this exclusive mutable borrow"
    )]
    pub fn flush_collect_matching(
        &mut self,
        now: Instant,
        owned: impl Fn(DeviceKind) -> bool,
    ) -> Vec<DeviceEvent> {
        let ready: Vec<String> = self
            .pending
            .iter()
            .filter(|(key, p)| {
                elapsed_since(now, p.since) >= self.debounce
                    && p.device
                        .as_ref()
                        .or_else(|| self.committed.get(*key))
                        .is_none_or(|device| owned(device.kind))
            })
            .map(|(k, _)| k.clone())
            .collect();

        let changed = !ready.is_empty();
        let mut events = Vec::new();
        for key in ready {
            let pending = self.pending.remove(&key).expect("key came from pending");
            let was_present = self.committed.contains_key(&key);

            match (pending.present, was_present) {
                (true, false) => {
                    if let Some(device) = pending.device {
                        self.committed.insert(key, device.clone());
                        events.push(DeviceEvent::DeviceAdded(device));
                    }
                }
                (true, true) => {
                    if let Some(mut device) = pending.device {
                        let previous = self.committed.get(&key).expect("was_present");
                        if previous.usb_attachment == device.usb_attachment {
                            carry_physical_identity(&mut device, previous);
                            carry_mode_ladders(&mut device, previous);
                        }
                        if pending.video_refresh && *previous != device {
                            events.push(DeviceEvent::DeviceAdded(device.clone()));
                        }
                        self.committed.insert(key, device);
                    }
                }
                (false, true) => {
                    let device = self.committed.remove(&key).expect("was_present");
                    events.push(DeviceEvent::DeviceRemoved(device.clone()));
                    if self.selected.as_deref() == Some(key.as_str()) {
                        self.selected = None;
                        events.push(DeviceEvent::SourceLost(device));
                    }
                }
                (false, false) => {
                    // Debounced burst that cancelled itself: never committed,
                    // so there is nothing to remove and no event to emit.
                }
            }
        }
        if changed {
            self.changed.notify_all();
        }
        events
    }

    /// The debounce window this registry commits intents after.
    #[must_use]
    pub fn debounce(&self) -> Duration {
        self.debounce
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

    /// Resolve an existing persisted ALSA-card selection to the current
    /// PipeWire node target. Unknown cards remain unknown; no other node is used.
    #[must_use]
    pub fn pipewire_target(&self, selection: &str) -> Option<String> {
        match AlsaPcmSpec::classify(selection) {
            AlsaPcmSpec::Opaque(target) => Some(target),
            AlsaPcmSpec::Card { .. } => pw_identity::resolve_target(
                selection,
                self.committed
                    .values()
                    .filter_map(|device| device.pipewire_node.as_ref()),
            )
            .map(str::to_string),
        }
    }

    /// Wait for the monitor to commit a selected PipeWire node, releasing the
    /// registry lock while blocked. Notifications include metadata-only updates.
    #[must_use]
    pub fn wait_for_pipewire_target(
        registry: &Mutex<Self>,
        selection: &str,
        bound: Duration,
    ) -> Option<String> {
        let guard = registry.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = Arc::clone(&guard.changed);
        let (guard, _) = changed
            .wait_timeout_while(guard, bound, |registry| {
                registry.pipewire_target(selection).is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        guard.pipewire_target(selection)
    }

    pub(crate) fn pipewire_registry_id(&self, node_address: &str) -> Option<String> {
        self.pending
            .iter()
            .filter_map(|(id, pending)| pending.device.as_ref().map(|device| (id, device)))
            .chain(self.committed.iter())
            .find(|(_, device)| {
                device
                    .pipewire_node
                    .as_ref()
                    .and_then(super::pw_identity::PipeWireNodeIdentity::node_address)
                    == Some(node_address)
            })
            .map(|(id, _)| id.clone())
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

/// Time elapsed from `earlier` to `now`, saturating to zero if the two
/// `Instant`s appear out of order. `Instant::duration_since` can underflow on a
/// reversed pair; the debounce filter must degrade to "not yet stable" rather
/// than panic the monitor thread.
fn elapsed_since(now: Instant, earlier: Instant) -> Duration {
    now.checked_duration_since(earlier)
        .unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::device::{DeviceKind, DiscoveredDevice};
    use super::super::event::{CollectingSink, DeviceEvent};
    use super::*;

    const DB: Duration = Duration::from_millis(100);

    fn reg(sink: &CollectingSink) -> DeviceRegistry {
        DeviceRegistry::with_debounce(DB, Arc::new(sink.clone()))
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
    fn pipewire_node_address_recovers_the_card_id_used_by_a_pending_add() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let node_address = "alsa_input.usb-DJI_Pocket3.analog-stereo";
        let device = DiscoveredDevice::audio("DJI Pocket 3", "hw:CARD=Pocket3")
            .with_id("hw:CARD=Pocket3")
            .with_pipewire_node(super::super::pw_identity::PipeWireNodeIdentity {
                node_name: Some(node_address.to_string()),
                alsa_card_id: Some("Pocket3".to_string()),
                alsa_card_name: Some("DJI Pocket 3".to_string()),
                alsa_card_index: Some("5".to_string()),
                object_serial: Some("71".to_string()),
            });
        r.observe_added(device, Instant::now());

        assert_eq!(
            r.pipewire_registry_id(node_address).as_deref(),
            Some("hw:CARD=Pocket3")
        );
    }

    #[test]
    fn clear_removes_committed_pending_and_selected_state_for_a_fresh_reseed() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();
        r.observe_added(DiscoveredDevice::audio("Old", "old-device"), t0);
        r.flush(t0 + DB);
        assert!(r.select("old-device"));
        r.observe_added(
            DiscoveredDevice::audio("Pending", "pending-device"),
            t0 + DB,
        );

        assert_eq!(r.clear(), 2, "remove plus selected-source loss");
        assert!(r.is_empty());
        assert_eq!(r.selected(), None);
        assert_eq!(r.flush(t0 + DB * 3), 0, "pending observations were cleared");
        assert_eq!(
            sink.tags(),
            vec!["device-added", "device-removed", "source-lost"]
        );
    }

    /// A re-enumeration re-runs the sysfs walk, and that walk answers `None`
    /// whenever the class entry is momentarily absent — which is the whole time
    /// libuvc holds a camera, and a window in the middle of any otherwise healthy
    /// session for a device that re-registers its node without leaving the bus.
    /// Copying that `None` into the committed record drops the camera out of its own
    /// physical group, and Auto audio — whose ONLY link from a camera to its ALSA
    /// card is that group — unbinds, then flaps back one enumeration later.
    #[test]
    fn a_metadata_refresh_may_update_a_group_but_never_erase_it() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        r.observe_added(
            DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1")
                .with_physical_group_id("usb:5-1"),
            t0,
        );
        r.flush(t0 + DB);

        let t1 = t0 + DB;
        r.observe_added(
            DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1"),
            t1,
        );
        r.flush(t1 + DB);
        assert_eq!(
            r.get("/dev/video1").unwrap().physical_group_id.as_deref(),
            Some("usb:5-1"),
            "a refresh whose walk found nothing must not unbind the device from its group",
        );

        // A unit that really moved ports: the fresh topology IS the truth.
        let t2 = t1 + DB;
        r.observe_added(
            DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1")
                .with_physical_group_id("usb:5-2"),
            t2,
        );
        r.flush(t2 + DB);
        assert_eq!(
            r.get("/dev/video1").unwrap().physical_group_id.as_deref(),
            Some("usb:5-2"),
            "a refresh that DID resolve a group replaces the stale one",
        );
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
        r.observe_added(dev, t0 + Duration::from_millis(10));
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

    #[test]
    fn flush_with_reversed_instant_does_not_panic() {
        let sink = CollectingSink::default();
        let mut r = reg(&sink);
        let t0 = Instant::now();

        // Observe at a FUTURE instant, then flush at an earlier one: the debounce
        // subtraction would underflow `Instant::duration_since`. Checked
        // subtraction must saturate to zero — the intent reads "not yet stable",
        // so nothing commits and the thread does not panic.
        let future = t0 + Duration::from_secs(60);
        r.observe_added(DiscoveredDevice::video("Cam", "/dev/video0"), future);

        assert_eq!(r.flush(t0), 0, "reversed instant flushes nothing");
        assert!(r.list().is_empty());
        assert!(sink.events().is_empty());

        // Sanity: once enough real time passes the same intent commits normally.
        assert_eq!(r.flush(future + DB), 1);
        assert_eq!(r.list().len(), 1);
    }
}
