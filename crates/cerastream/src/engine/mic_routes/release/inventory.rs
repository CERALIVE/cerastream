//! Read-only DV queries and native close share a gate on each existing node key.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gstreamer as gst;
use parking_lot::{Condvar, Mutex};

// Leave most of RELEASE_WAIT to the actual NULL transition.
const READ_GRACE: Duration = Duration::from_millis(25);

#[derive(Debug, Default)]
struct Node {
    reader: Option<Reader>,
    closers: usize,
}

#[derive(Debug)]
enum Reader {
    Probing,
    DrainingUntil(Instant),
}

#[derive(Debug, Default)]
pub(super) struct InventoryReads {
    nodes: Mutex<HashMap<String, Node>>,
    changed: Condvar,
    #[cfg(test)]
    wait_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl InventoryReads {
    pub(super) fn deadline() -> Instant {
        Instant::now() + READ_GRACE
    }

    pub(super) fn read<T>(&self, path: &str, probe: impl FnOnce() -> T) -> Option<T> {
        {
            let mut nodes = self.nodes.lock();
            let node = nodes.entry(path.to_owned()).or_default();
            if node.closers != 0 || node.reader.is_some() {
                return None;
            }
            node.reader = Some(Reader::Probing);
        }
        let _read = Read { owner: self, path };
        Some(probe())
    }

    pub(super) fn closing<T>(
        &self,
        element: &gst::Element,
        deadline: Instant,
        close: impl FnOnce(&gst::Element) -> T,
    ) -> T {
        let mut nodes = super::opened_on(element);
        // A pipeline and its detached children can share nodes.
        nodes.sort_unstable();
        nodes.dedup();
        let _closing = Closing {
            owner: self,
            paths: &nodes,
        };
        {
            // Publish the whole close at once. These reservations exclude new
            // inventory reads, not other closes: no peer owns a lock we need.
            let mut state = self.nodes.lock();
            for path in &nodes {
                let node = state.entry(path.clone()).or_default();
                node.closers += 1;
                if matches!(node.reader, Some(Reader::Probing)) {
                    node.reader = Some(Reader::DrainingUntil(deadline));
                }
            }
            loop {
                let until = nodes
                    .iter()
                    .filter_map(|path| match state.get(path)?.reader {
                        Some(Reader::DrainingUntil(until)) => Some(until),
                        Some(Reader::Probing) | None => None,
                    })
                    .max()
                    .map(|until| until.min(deadline));
                let Some(until) = until.filter(|until| Instant::now() < *until) else {
                    break;
                };
                #[cfg(test)]
                let entered = self.wait_entered.lock().take();
                #[cfg(test)]
                if let Some(entered) = entered {
                    let _observer = entered.send(());
                }
                self.changed.wait_until(&mut state, until);
            }
        }
        // A driver call cannot be cancelled here. Once its grace is spent,
        // attempt NULL anyway and let the native result decide release.
        close(element)
    }
}

struct Read<'a> {
    owner: &'a InventoryReads,
    path: &'a str,
}

impl Drop for Read<'_> {
    fn drop(&mut self) {
        let mut nodes = self.owner.nodes.lock();
        if let Some(node) = nodes.get_mut(self.path) {
            node.reader = None;
            if node.closers == 0 {
                nodes.remove(self.path);
            }
        }
        self.owner.changed.notify_all();
    }
}

struct Closing<'a> {
    owner: &'a InventoryReads,
    paths: &'a [String],
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        let mut nodes = self.owner.nodes.lock();
        for path in self.paths {
            if let Some(node) = nodes.get_mut(path) {
                node.closers -= 1;
                if node.closers == 0 && node.reader.is_none() {
                    nodes.remove(path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gst::prelude::*;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn inventory_read_already_running_defers_the_native_camera_close() {
        gst::init().unwrap();
        let bound = Duration::from_secs(5);
        let path = "/dev/video-inventory-returning";
        let camera = gst::ElementFactory::make("fakesrc")
            .name(crate::engine::capture_rebind::bus_error::capture_leg_element_name(path, 0))
            .build()
            .unwrap();
        camera.set_state(gst::State::Ready).unwrap();
        let inventory = InventoryReads::default();
        let (at_wait, waiting) = mpsc::channel();
        *inventory.wait_entered.lock() = Some(at_wait);
        let (ready, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        thread::scope(|scope| {
            let read = scope.spawn(|| {
                inventory.read(path, move || {
                    ready.send(()).unwrap();
                    resume.recv_timeout(bound).unwrap();
                })
            });
            entered.recv_timeout(bound).unwrap();
            let close = scope.spawn(|| {
                inventory.closing(&camera, Instant::now() + bound, super::super::request_null)
            });
            waiting
                .recv_timeout(bound)
                .expect("close did not drain the reader");
            assert_eq!(camera.current_state(), gst::State::Ready);
            release.send(()).unwrap();
            assert_eq!(read.join().unwrap(), Some(()));
            assert!(close.join().unwrap());
            assert_eq!(camera.current_state(), gst::State::Null);
        });
    }
}
