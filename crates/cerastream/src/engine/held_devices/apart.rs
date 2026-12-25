//! While the engine has a camera open through libuvc, its number is free, and the kernel can
//! give it to the next camera plugged in. The number stays the ID of the open one, or of the
//! one that was closed a moment ago, for as long as that is plugged in. The other camera gets
//! a name of its own, so both are listed, and either can be picked.

use cerastream_core::sources::{stable_identity, still_plugged_in, DeviceKind, DiscoveredDevice};

use super::{another_camera, merge_held, renumbered};
use crate::engine::capture::resolve::sysfs_root;

/// The name of `row`, whose number is the ID of another camera: its identity, or its USB port
/// if it reports none or `shares` it with another camera.
pub(super) fn name_of(
    row: &DiscoveredDevice,
    shares: bool,
    used: impl Fn(&String) -> bool,
) -> String {
    let identity = stable_identity(row).filter(|_| !shares);
    let name = identity.or_else(|| row.physical_group_id.clone());
    let mut name = name.unwrap_or_else(|| row.id.clone());
    while used(&name) {
        name.push('\'');
    }
    name
}

/// Names the `rows` that have the number of one of `cameras` that is still plugged in, and
/// returns the new names. A row of a camera the stream `knows` gets that one's ID instead, and
/// is not among them. It reads the USB ports, so call it without the engine lock.
pub(super) fn name_apart(
    rows: &mut [DiscoveredDevice],
    cameras: &[DiscoveredDevice],
    knows: &[DiscoveredDevice],
) -> Vec<String> {
    let root = sysfs_root();
    let mut names = Vec::new();
    for camera in cameras {
        let has_its_number =
            |row: &DiscoveredDevice| row.id == camera.id && another_camera(row, camera);
        let at = rows.iter().position(has_its_number);
        let Some(at) = at.filter(|_| still_plugged_in(&root, camera)) else {
            continue;
        };
        let row = &rows[at];
        let others = || cameras.iter().chain(knows);
        let own = knows.iter().find(|own| renumbered(row, own));
        if let Some(own) = own.filter(|own| rows.iter().all(|row| row.id != own.id)) {
            rows[at].id.clone_from(&own.id);
            continue;
        }
        let identity = stable_identity(row);
        let shares = others().any(|other| stable_identity(other) == identity);
        let used = |id: &String| others().chain(rows.iter()).any(|other| other.id == *id);
        let name = name_of(row, shares, used);
        rows[at].id.clone_from(&name);
        names.push(name);
    }
    names
}

/// The name another camera had while its number was taken stays good after that. If no row has
/// `id`, the one camera it fits gets it again.
pub(in crate::engine) fn keep_name(rows: &mut [DiscoveredDevice], id: &str) {
    if rows.iter().any(|row| row.id == id) {
        return;
    }
    let mut named = rows.iter_mut().filter(|row| {
        let port = row.physical_group_id.as_deref();
        row.kind == DeviceKind::Video
            && (port == Some(id) || stable_identity(row).as_deref() == Some(id))
    });
    if let (Some(row), None) = (named.next(), named.next()) {
        id.clone_into(&mut row.id);
    }
}

/// `rows` with `cameras`, which the engine has open or has just closed.
pub(in crate::engine) fn beside(
    mut rows: Vec<DiscoveredDevice>,
    cameras: &[DiscoveredDevice],
    knows: &[DiscoveredDevice],
) -> Vec<DiscoveredDevice> {
    name_apart(&mut rows, cameras, knows);
    merge_held(rows, cameras)
}
