//! Two cameras of one model can report one serial, so discovery gives them one identity. Only
//! their USB ports tell them apart, and only while the first one is still plugged in: once it
//! is not, the other can be the same camera, replugged.

use cerastream_core::sources::{still_plugged_in, DiscoveredDevice};

use crate::engine::capture::resolve::sysfs_root;

/// The IDs of rows that report the identity of a camera of the stream, each with that camera.
pub(super) type Twins = Vec<(String, DiscoveredDevice)>;

/// `present` without the rows that are a camera of the stream on its new port. It reads the
/// USB ports, so call it without the engine lock.
pub(super) fn without_replugged(
    (mut present, twins): (Vec<DiscoveredDevice>, Twins),
) -> Vec<DiscoveredDevice> {
    let root = sysfs_root();
    for (id, camera) in twins {
        if !still_plugged_in(&root, &camera) {
            present.retain(|row| row.id != id);
        }
    }
    present
}
