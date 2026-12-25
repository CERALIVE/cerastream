//! Cameras this engine has closed for good: a stream that ended or was replaced, a Start that
//! failed, or the idle preview had them open through libuvc. Discovery lists one again only
//! about half a second after its close, so without a record a camera that never left was gone
//! from `list-devices` for that long, and a Start in that time was refused or went without it.
//! A running stream has records of its own for the cameras it knows.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use cerastream_core::sources::{attachment_stands, DiscoveredDevice};

use super::{another_camera, beside, renumbered};
use crate::engine::capture::resolve::sysfs_root;
use crate::engine::capture_resilience::recovery_lanes::should_reset_on_added;
use crate::engine::{Engine, Inner, Session};

/// Cameras that are being closed, or were closed a moment ago.
#[derive(Clone, Default)]
pub(in crate::engine) struct Closed {
    cameras: Vec<DiscoveredDevice>,
    /// When the last one was closed. Unset until then.
    at: Arc<OnceLock<Instant>>,
}

/// The record of the last stream and the last Start. The idle preview reads it too, and never
/// takes the engine lock.
pub(in crate::engine) type SharedClosed = Arc<parking_lot::Mutex<Closed>>;

impl Closed {
    /// The cameras of `before`, and those that came since. Each has one name, its first.
    pub(in crate::engine) fn since(
        before: Vec<DiscoveredDevice>,
        now: Vec<DiscoveredDevice>,
    ) -> Self {
        let mut cameras = before;
        for row in now {
            if listed_as(&row, &cameras.iter().collect::<Vec<_>>()).is_none() {
                cameras.push(row);
            }
        }
        Self::new(cameras)
    }

    pub(in crate::engine) fn new(cameras: Vec<DiscoveredDevice>) -> Self {
        Self {
            cameras,
            at: Arc::default(),
        }
    }

    /// Nothing has the cameras open any more. Also said of a record that a later one replaced.
    pub(in crate::engine) fn done(&self) {
        self.at.get_or_init(Instant::now);
    }

    /// The cameras, for as long as discovery adding one again is still our own doing.
    pub(in crate::engine) fn recent(&self) -> &[DiscoveredDevice] {
        let at = self.at.get().copied();
        if at.is_some() && should_reset_on_added(Instant::now(), at) {
            return &[];
        }
        &self.cameras
    }
}

/// The row discovery has for `camera` by now, under whatever number.
pub(in crate::engine) fn listed_as<'a>(
    camera: &DiscoveredDevice,
    rows: &[&'a DiscoveredDevice],
) -> Option<&'a DiscoveredDevice> {
    let own = |row: &&DiscoveredDevice| {
        renumbered(row, camera) || row.id == camera.id && !another_camera(row, camera)
    };
    rows.iter().copied().find(own)
}

impl Inner {
    /// `session` is about to close its cameras. The record says when it has.
    pub(in crate::engine) fn closing(&mut self, session: &Session) -> Closed {
        let mut cameras = session.held_devices();
        cameras.extend(session.reopening_devices());
        // A Start that fails has closed cameras no leg of it has.
        let mut closed = self.closed.lock();
        cameras.extend_from_slice(closed.recent());
        *closed = Closed::new(cameras);
        closed.clone()
    }
}

impl Engine {
    /// `rows` [`beside_closed`] ones, but for those the stream knows, or had lost before the
    /// change that is running.
    pub(in crate::engine) fn with_closed(
        &self,
        rows: Vec<DiscoveredDevice>,
    ) -> Vec<DiscoveredDevice> {
        let (picks, mut closed, known, lost) = {
            let inner = self.inner.lock();
            let known: Vec<_> = match &inner.session {
                Some(session) => session.known_cameras().cloned().collect(),
                None => inner.rebuild.known.clone(),
            };
            let picks = inner.start_picks.iter().filter(|pick| pick.listed);
            let picks: Vec<_> = picks.map(|pick| pick.row.clone()).collect();
            let closed = inner.closed.lock().recent().to_vec();
            (picks, closed, known, inner.rebuild.lost.clone())
        };
        closed.extend(self.preview_leg.closed_device());
        let of_the_stream = |camera: &DiscoveredDevice| {
            let own = |known: &DiscoveredDevice| known.id == camera.id || renumbered(known, camera);
            lost.iter().any(|(id, _)| *id == camera.id) || known.iter().any(own)
        };
        beside_closed(rows, &picks, &closed, of_the_stream)
    }
}

/// `rows` with the `closed` cameras and the `picks` of the Start that is running, but for those
/// to `skip`. Discovery can have one back under another number, and another camera under its
/// own. A closed one then has its new row, but a pick keeps its name until the stream has it.
/// Only the USB unit discovery verified, read here, so call it without the engine lock, tells
/// the others from an unplug.
pub(in crate::engine) fn beside_closed(
    mut rows: Vec<DiscoveredDevice>,
    picks: &[DiscoveredDevice],
    closed: &[DiscoveredDevice],
    skip: impl Fn(&DiscoveredDevice) -> bool,
) -> Vec<DiscoveredDevice> {
    let root = sysfs_root();
    let has_its_name = |row: &DiscoveredDevice, camera: &DiscoveredDevice| {
        row.id == camera.id && !another_camera(row, camera)
    };
    for (at, camera) in picks.iter().chain(closed).enumerate() {
        if skip(camera) || !attachment_stands(&root, camera) {
            continue;
        }
        // The other input of the same USB device has a name of its own in the record.
        let moved = |row: &DiscoveredDevice| {
            renumbered(row, camera) && !closed.iter().any(|own| has_its_name(row, own))
        };
        if rows.iter().all(|row| !has_its_name(row, camera)) {
            if let Some(row) = rows.iter_mut().find(|row| moved(row)) {
                if at >= picks.len() {
                    continue;
                }
                row.id.clone_from(&camera.id);
            }
        }
        rows = beside(rows, std::slice::from_ref(camera), closed);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;
    use std::time::Duration;

    /// A camera the kernel never takes back is lost in the end, wherever its unit stands.
    #[test]
    fn a_closed_camera_is_kept_until_discovery_has_had_its_time() {
        let mut closed = Closed::new(vec![DiscoveredDevice::video("camera", "/dev/video1")]);
        assert_eq!(closed.recent().len(), 1, "still closing");
        closed.done();
        assert_eq!(closed.recent().len(), 1, "just closed");
        let window = Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
        let long_ago = Instant::now().checked_sub(window).unwrap();
        closed.at = Arc::new(OnceLock::from(long_ago));
        assert!(closed.recent().is_empty());
        closed.done();
        assert!(closed.recent().is_empty(), "closed once");
    }
}
