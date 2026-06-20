//! Device lifecycle events and the sink they are emitted through.
//!
//! [`DeviceRegistry`](crate::sources::DeviceRegistry) emits [`DeviceEvent`]s
//! through an [`EventSink`]. The production sink is an
//! [`std::sync::mpsc::Sender`] the IPC server drains (events become
//! `subscribe-events` notifications, ADR-0002 §6); the registry never blocks on
//! a slow or disconnected consumer.

use super::device::DiscoveredDevice;

/// A change in the set of discovered capture devices, after debounce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    /// A device became present (first commit, or returned after debounce).
    DeviceAdded(DiscoveredDevice),
    /// A device left the set. Carries the last-known record.
    DeviceRemoved(DiscoveredDevice),
    /// The currently-selected device was removed — the switcher must react.
    /// Emitted in addition to [`DeviceEvent::DeviceRemoved`] for that device.
    SourceLost(DiscoveredDevice),
}

impl DeviceEvent {
    /// Stable tag for logs/evidence.
    #[must_use]
    pub fn tag(&self) -> &'static str {
        match self {
            DeviceEvent::DeviceAdded(_) => "device-added",
            DeviceEvent::DeviceRemoved(_) => "device-removed",
            DeviceEvent::SourceLost(_) => "source-lost",
        }
    }

    #[must_use]
    pub fn device(&self) -> &DiscoveredDevice {
        match self {
            DeviceEvent::DeviceAdded(d)
            | DeviceEvent::DeviceRemoved(d)
            | DeviceEvent::SourceLost(d) => d,
        }
    }
}

/// Where the registry sends its events. Implemented for
/// [`std::sync::mpsc::Sender`] so the IPC layer can own the receiving end.
///
/// `Send + Sync` so the registry can hold the sink behind a shared
/// `Arc<dyn EventSink>`: the device monitor clones that handle and emits
/// *outside* the registry lock (a slow or panicking consumer must neither stall
/// device discovery nor poison the registry mutex).
pub trait EventSink: Send + Sync {
    fn emit(&self, event: DeviceEvent);
}

impl EventSink for std::sync::mpsc::Sender<DeviceEvent> {
    fn emit(&self, event: DeviceEvent) {
        // A disconnected receiver must never stall device discovery.
        let _ = self.send(event);
    }
}

/// A no-op sink for callers that only want the registry's `list()` view.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl EventSink for NullSink {
    fn emit(&self, _event: DeviceEvent) {}
}

#[cfg(test)]
pub(crate) use test_sink::CollectingSink;

#[cfg(test)]
mod test_sink {
    use std::sync::{Arc, Mutex};

    use super::{DeviceEvent, EventSink};

    /// Records every emitted event so registry tests can assert on the sequence.
    #[derive(Debug, Default, Clone)]
    pub(crate) struct CollectingSink {
        events: Arc<Mutex<Vec<DeviceEvent>>>,
    }

    impl CollectingSink {
        pub(crate) fn events(&self) -> Vec<DeviceEvent> {
            self.events.lock().unwrap().clone()
        }

        pub(crate) fn tags(&self) -> Vec<&'static str> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .map(DeviceEvent::tag)
                .collect()
        }
    }

    impl EventSink for CollectingSink {
        fn emit(&self, event: DeviceEvent) {
            self.events.lock().unwrap().push(event);
        }
    }
}
