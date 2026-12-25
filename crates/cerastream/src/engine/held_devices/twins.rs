//! Two cameras of one model can report one serial, so discovery gives them one identity. Only
//! their USB ports tell them apart, and only while the first one is still plugged in: once it
//! is not, the other can be the same camera, replugged.

use cerastream_core::sources::{
    attachment_stands, same_physical_group, stable_identity, still_plugged_in, DiscoveredDevice,
};

use super::{another_camera, name_apart, name_of, renumbered, taken};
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

/// Tells the rows apart whose identity several of the `known` cameras report, and answers with
/// the ID of each one that is the return of a `lost` camera, and the ID of that camera.
///
/// The USB port tells first. On a port that none of them had, a row can be any of those that are
/// unplugged. So it is the operator's `pick`, if that is one of them, whatever its number. A row
/// of a camera whose dead leg is still open is left out until the engine has noticed.
fn place_twins(
    present: &mut Vec<DiscoveredDevice>,
    known: &[DiscoveredDevice],
    lost: &[(String, Option<String>)],
    pick: Option<&str>,
) -> Vec<(String, String)> {
    let root = sysfs_root();
    let waits = |camera: &DiscoveredDevice| lost.iter().any(|(id, _)| *id == camera.id);
    let mut all: Vec<_> = known.iter().collect();
    all.sort_by_key(|camera| !waits(camera));
    let camera = |id: &String| known.iter().find(|camera| camera.id == *id);
    let at_port = |row| at_its_port(row, &all).and_then(camera);
    let mut places: Vec<_> = present.iter().map(at_port).collect();
    all.sort_by_key(|camera| Some(camera.id.as_str()) != pick);
    for camera in all {
        let identity = stable_identity(camera);
        let twins = || known.iter().filter(|own| stable_identity(own) == identity);
        if twins().count() < 2 {
            continue;
        }
        let elsewhere =
            |at: &usize| places[*at].is_none() && twins().all(|own| is_twin(&present[*at], own));
        let mut rows = (0..present.len()).filter(elsewhere);
        let own = rows.clone().find(|at| present[*at].id == camera.id);
        let Some(at) = own.or_else(|| rows.next()) else {
            continue;
        };
        let mut placed = places.iter().flatten();
        if placed.all(|own| own.id != camera.id) && !still_plugged_in(&root, camera) {
            places[at] = Some(camera);
        }
    }
    let mut twins = Vec::new();
    for (at, own) in places.into_iter().enumerate().rev() {
        let Some(own) = own else { continue };
        let listed = &present[at].id;
        if !waits(own) {
            if *listed != own.id {
                present.remove(at);
            }
            continue;
        }
        if *listed != own.id && camera(listed).is_some() {
            let used =
                |id: &String| camera(id).is_some() || present.iter().any(|row| row.id == *id);
            let free = present.iter().all(|row| row.id != own.id);
            let id = free.then(|| own.id.clone());
            present[at].id = id.unwrap_or_else(|| name_of(&present[at], true, used));
        }
        twins.push((present[at].id.clone(), own.id.clone()));
    }
    twins
}

/// Whether `row` is another camera than `camera` that reports the same identity.
fn is_twin(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    let identity = stable_identity(camera);
    identity.is_some() && stable_identity(row) == identity && another_camera(row, camera)
}

/// Whether `row` is another camera than the one that was passed through and is `lost`, although
/// it reports the same identity: that one is still plugged in, or this one was `beside` it.
pub(super) fn beside_passthrough(
    row: &DiscoveredDevice,
    lost: &DiscoveredDevice,
    beside: &[DiscoveredDevice],
) -> bool {
    let root = sysfs_root();
    let port = row.physical_group_id.as_deref();
    let there = |twin: &DiscoveredDevice| {
        same_physical_group(twin.physical_group_id.as_deref(), port)
            && attachment_stands(&root, twin)
    };
    !renumbered(row, lost) && (still_plugged_in(&root, lost) || beside.iter().any(there))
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
        twins: Vec<(String, String)>,
        present: &[DiscoveredDevice],
    ) -> Self {
        let root = sysfs_root();
        let has_twin = |camera: &&DiscoveredDevice| present.iter().any(|row| is_twin(row, camera));
        let here = known.iter().filter(has_twin);
        let here = here.filter(|camera| still_plugged_in(&root, camera));
        Self {
            here: here.cloned().collect(),
            twins,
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
    /// the number it has, and [`Self::set_aside_taken`] gives it its own place, unless it has a
    /// twin in the stream ([`place_twins`]). The second answer tells it from that one.
    pub(in crate::engine) fn returning_cameras(
        &self,
        present: Vec<DiscoveredDevice>,
    ) -> (Vec<DiscoveredDevice>, StillHere) {
        let (named, lost, known, pick) = {
            let inner = self.inner.lock();
            let Some(session) = &inner.session else {
                return (present, StillHere::default());
            };
            let known: Vec<_> = session.known_cameras().cloned().collect();
            let pick = session.rebind.as_ref();
            let pick = pick.and_then(|ctx| Some(ctx.operator_active.as_ref()?.id.clone()));
            let named = inner.under_own_ids(present);
            (named, session.lost_cameras(), known, pick)
        };
        let mut present = without_replugged(named);
        let twins = place_twins(&mut present, &known, &lost, pick.as_deref());
        let here = StillHere::among(&known, twins, &present);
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

    /// The cameras discovery lists beside `camera` that report its identity.
    pub(in crate::engine) fn twins_of(&self, camera: &DiscoveredDevice) -> Vec<DiscoveredDevice> {
        let mut twins = self.build_cameras();
        twins.retain(|row| is_twin(row, camera));
        twins
    }

    /// Adds the `present` twins of the camera that is passed through to those it had at the
    /// Start. Once it is unplugged, only this tells them from its return on another port.
    pub(in crate::engine) fn note_twins(&self, present: &[DiscoveredDevice]) {
        let passed_through = {
            let inner = self.inner.lock();
            let session = inner.session.as_ref();
            session.and_then(|session| {
                let camera = session.passthrough_camera.clone()?;
                Some((
                    session.session_id.clone(),
                    camera,
                    session.passthrough_twins.clone(),
                ))
            })
        };
        let Some((session_id, camera, mut twins)) = passed_through else {
            return;
        };
        let new = present.iter().filter(|row| {
            let mut noted = twins.iter();
            is_twin(row, &camera) && noted.all(|twin| twin.usb_attachment != row.usb_attachment)
        });
        let new: Vec<_> = new.cloned().collect();
        if new.is_empty() || !still_plugged_in(&sysfs_root(), &camera) {
            return;
        }
        twins.extend(new);
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut();
        if let Some(session) = session.filter(|session| session.session_id == session_id) {
            session.passthrough_twins = twins;
        }
    }
}
