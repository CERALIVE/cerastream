//! Read-only DV queries and native close share a gate on each existing node key.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use gstreamer as gst;
use parking_lot::{Mutex, RwLock};

type NodeGate = RwLock<()>;

#[derive(Debug, Default)]
pub(super) struct InventoryReads(Mutex<HashMap<String, Weak<NodeGate>>>);

impl InventoryReads {
    pub(super) fn read<T>(&self, path: &str, probe: impl FnOnce() -> T) -> Option<T> {
        let gate = self.node(path);
        let _read = gate.try_read()?;
        Some(probe())
    }

    pub(super) fn closing<T>(
        &self,
        element: &gst::Element,
        close: impl FnOnce(&gst::Element) -> T,
    ) -> T {
        let mut nodes = super::opened_on(element);
        // A pipeline and its detached children can share nodes.
        nodes.sort_unstable();
        nodes.dedup();
        let gates: Vec<_> = nodes.iter().map(|node| self.node(node)).collect();
        let _closing: Vec<_> = gates.iter().map(|gate| gate.write()).collect();
        close(element)
    }

    fn node(&self, path: &str) -> Arc<NodeGate> {
        let mut nodes = self.0.lock();
        if let Some(gate) = nodes.get(path).and_then(Weak::upgrade) {
            return gate;
        }
        nodes.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(NodeGate::default());
        nodes.insert(path.to_owned(), Arc::downgrade(&gate));
        gate
    }
}
