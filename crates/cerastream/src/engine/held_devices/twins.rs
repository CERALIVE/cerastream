//! Two cameras of one model can report one serial, so discovery gives them one identity. Only
//! their USB ports tell them apart, and only while the first one is still plugged in: once it
//! is not, the other can be the same camera, replugged.

use cerastream_core::sources::{
    same_physical_group, stable_identity, still_plugged_in, DiscoveredDevice,
};

use super::{another_camera, name_apart, renumbered, taken};
use crate::engine::capture::resolve::sysfs_root;
use crate::engine::Engine;

/// The IDs of rows that report the identity of a camera of the stream, each with that camera.
pub(super) type Twins = Vec<(String, DiscoveredDevice)>;

/// If several of the `known` cameras report the identity of `row`, the ID of the one that was
/// on its USB port. The kernel gives a camera that comes back any free number, so the number
/// can be that of its twin.
pub(super) fn at_its_port<'a>(
    row: &DiscoveredDevice,
    known: &'a [&DiscoveredDevice],
) -> Option<&'a String> {
    let identity = stable_identity(row)?;
    let twins = || {
        let same = |own: &&&DiscoveredDevice| stable_identity(own).as_ref() == Some(&identity);
        known.iter().filter(same)
    };
    let mut named = twins().filter(|own| own.id == row.id && !another_camera(row, own));
    let own = named
        .next()
        .or_else(|| twins().find(|own| renumbered(row, own)))?;
    let shared = twins().any(|twin| another_camera(row, twin));
    shared.then_some(&own.id)
}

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

/// The cameras of the stream that are still plugged in while discovery lists another one with
/// their identity: just after the engine has closed one, or while it hangs. The other one is
/// not its return. Nor is a row the return of one camera if it is that one's twin, and the
/// stream waits for the twin as well.
#[derive(Default)]
pub(in crate::engine) struct StillHere {
    here: Vec<DiscoveredDevice>,
    /// The ID of each such row, with that of the camera it is.
    twins: Vec<(String, String)>,
}

impl StillHere {
    fn among(
        known: &[DiscoveredDevice],
        lost: &[(String, Option<String>)],
        present: &[DiscoveredDevice],
    ) -> Self {
        let root = sysfs_root();
        let has_twin = |camera: &&DiscoveredDevice| {
            let identity = stable_identity(camera);
            let twin = |row: &DiscoveredDevice| {
                stable_identity(row) == identity && another_camera(row, camera)
            };
            identity.is_some() && present.iter().any(twin)
        };
        let here = known.iter().filter(has_twin);
        let here = here.filter(|camera| still_plugged_in(&root, camera));
        let all: Vec<_> = known.iter().collect();
        let twins = present.iter().filter_map(|row| {
            let own = at_its_port(row, &all)?;
            let waited_for = lost.iter().any(|(id, _)| id == own);
            waited_for.then(|| (row.id.clone(), own.clone()))
        });
        Self {
            here: here.cloned().collect(),
            twins: twins.collect(),
        }
    }

    /// Whether `row` cannot be `camera`, whatever identity it reports.
    pub(in crate::engine) fn tells_apart(
        &self,
        camera: Option<&DiscoveredDevice>,
        row: &DiscoveredDevice,
    ) -> bool {
        camera.is_some_and(|camera| {
            let port = camera.physical_group_id.as_deref();
            let mut here = self.here.iter();
            let mut twins = self.twins.iter();
            another_camera(row, camera)
                && (here.any(|own| same_physical_group(own.physical_group_id.as_deref(), port))
                    || twins.any(|(id, own)| *id == row.id && *own != camera.id))
        })
    }
}

impl Engine {
    /// `present` for a recovery pass: another camera on the number of one that is still plugged
    /// in is named apart, so it is no return of that one. A camera the stream lost itself keeps
    /// the number it has, and [`Self::set_aside_taken`] gives it its own place. The second
    /// answer tells such a camera from its twin.
    pub(in crate::engine) fn returning_cameras(
        &self,
        present: Vec<DiscoveredDevice>,
    ) -> (Vec<DiscoveredDevice>, StillHere) {
        let (named, lost, known) = {
            let inner = self.inner.lock();
            let Some(session) = &inner.session else {
                return (present, StillHere::default());
            };
            let known: Vec<_> = session.known_cameras().cloned().collect();
            (inner.under_own_ids(present), session.lost_cameras(), known)
        };
        let mut present = without_replugged(named);
        let here = StillHere::among(&known, &lost, &present);
        let record = |id: &str| known.iter().find(|camera| camera.id == id);
        let own = |row: &DiscoveredDevice| {
            let identity = stable_identity(row);
            let mut others = lost.iter().filter(|(id, _)| *id != row.id);
            let returns = |(id, known): &(String, Option<String>)| {
                *known == identity && !here.tells_apart(record(id), row)
            };
            identity.is_some() && others.any(returns)
        };
        let new: Vec<_> = present.iter().filter(|row| !own(row)).cloned().collect();
        let mut taken_from = known.clone();
        taken_from.retain(|camera| taken(&new, camera));
        name_apart(&mut present, &taken_from, &known);
        (present, here)
    }
}
