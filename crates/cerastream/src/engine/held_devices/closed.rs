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

impl Closed {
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
        cameras.extend_from_slice(self.closed.recent());
        self.closed = Closed::new(cameras);
        self.closed.clone()
    }
}

impl Engine {
    /// `rows` with the cameras this engine has just closed, but for those the stream knows, or
    /// had lost before the change that is running. One that is listed again, under whatever
    /// number, has its row. Only the USB unit discovery verified, read here without the engine
    /// lock, tells the others from an unplug.
    pub(in crate::engine) fn with_closed(
        &self,
        mut rows: Vec<DiscoveredDevice>,
    ) -> Vec<DiscoveredDevice> {
        let (mut closed, known, lost) = {
            let inner = self.inner.lock();
            let known: Vec<_> = match &inner.session {
                Some(session) => session.known_cameras().cloned().collect(),
                None => inner.rebuild.known.clone(),
            };
            let lost = inner.rebuild.lost.clone();
            (inner.closed.recent().to_vec(), known, lost)
        };
        closed.extend(self.preview_leg.closed_device());
        let root = sysfs_root();
        for camera in closed.clone() {
            let own =
                |known: &DiscoveredDevice| known.id == camera.id || renumbered(known, &camera);
            if !known.iter().any(own)
                && lost.iter().all(|(id, _)| *id != camera.id)
                && !rows.iter().any(|row| renumbered(row, &camera))
                && attachment_stands(&root, &camera)
            {
                rows = beside(rows, &[camera], &closed);
            }
        }
        rows
    }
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
