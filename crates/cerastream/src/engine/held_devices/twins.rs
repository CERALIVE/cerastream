//! Which returning camera fills which place of the stream. [`Places::fill`] is the one rule for
//! it: the recovery pass, every rebuild and `list-devices` ask that.
//!
//! Two cameras of one model can report one serial, or none, so discovery gives them one identity.
//! Only their USB ports tell them apart. A row is the camera that was on its port, under any
//! number and at any USB address. On a port that none with its identity had, it can be any of
//! those that are unplugged, and then the operator's pick comes first. A camera that is still
//! plugged in keeps its place, also while it hangs.

use std::collections::BTreeMap;

use cerastream_core::sources::{stable_identity, still_plugged_in, DiscoveredDevice};

use super::{another_camera, at_port, attachment_moved, name_apart, renumbered, taken};
use crate::engine::capture::resolve::sysfs_root;
use crate::engine::capture_resilience::StartOrigin;
use crate::engine::{Engine, Inner};

/// What the stream keeps of one of its cameras.
#[derive(Clone)]
pub(super) struct Place {
    pub(super) id: String,
    /// What its return is matched by.
    pub(super) identity: Option<String>,
    /// Its record, unless only the identity outlived the stream that had it.
    camera: Option<DiscoveredDevice>,
    /// The stream has lost it.
    pub(super) waits: bool,
    /// It was plugged in beside a camera that was passed through, and no stream had it open.
    pub(super) beside: bool,
}

/// The places of a stream, read under the engine lock.
#[derive(Clone, Default)]
pub(super) struct Places {
    places: Vec<Place>,
    /// The camera the operator picked, or the main one and the inset of a layout.
    picks: Vec<String>,
}

impl Places {
    /// The `known` cameras, and those that are `lost`. `identities` has some whose record is gone.
    pub(super) fn new(
        known: &[DiscoveredDevice],
        lost: &[(String, Option<String>)],
        identities: &BTreeMap<String, Option<String>>,
        picks: Vec<String>,
    ) -> Self {
        let place = |id: &String, identity: &Option<String>, waits| Place {
            id: id.clone(),
            identity: identity.clone(),
            camera: known.iter().find(|own| own.id == *id).cloned(),
            waits,
            beside: false,
        };
        let mut places: Vec<_> = lost.iter().map(|(id, own)| place(id, own, true)).collect();
        let records = known
            .iter()
            .map(|own| (own.id.clone(), stable_identity(own)));
        let unrecorded = identities.iter().map(|(id, own)| (id.clone(), own.clone()));
        for (id, identity) in records.chain(unrecorded) {
            if places.iter().all(|own| own.id != id) {
                places.push(place(&id, &identity, false));
            }
        }
        Self { places, picks }
    }

    /// Adds the cameras that were beside the one that was passed through.
    pub(super) fn beside(mut self, twins: &[DiscoveredDevice]) -> Self {
        for twin in twins {
            let mut known = self.places.iter().filter_map(|own| own.camera.as_ref());
            if known.all(|own| !at_port(twin, own)) {
                self.places.push(Place {
                    id: twin.id.clone(),
                    identity: stable_identity(twin),
                    camera: Some(twin.clone()),
                    waits: false,
                    beside: true,
                });
            }
        }
        self
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Place> {
        self.places.iter()
    }

    /// The place each of the `rows` fills, if any. It reads the USB ports, so call it without
    /// the engine lock.
    pub(super) fn fill<'a>(&'a self, rows: &[DiscoveredDevice]) -> Vec<Option<&'a Place>> {
        let root = sysfs_root();
        let identities: Vec<_> = rows.iter().map(stable_identity).collect();
        let mut filled: Vec<Option<&'a Place>> = vec![None; rows.len()];
        let mut order: Vec<&'a Place> = self.places.iter().collect();
        let mut give = |order: &[&'a Place], fits: &dyn Fn(&DiscoveredDevice, &Place) -> bool| {
            for &place in order {
                if filled.iter().flatten().any(|own| std::ptr::eq(*own, place)) {
                    continue;
                }
                let free = (0..rows.len()).filter(|at| {
                    filled[*at].is_none()
                        && identities[*at] == place.identity
                        && fits(&rows[*at], place)
                });
                // Of several rows, the one with its number.
                if let Some(at) = free.min_by_key(|at| rows[*at].id != place.id) {
                    filled[at] = Some(place);
                }
            }
        };
        // The camera that was on that port. One USB device can have two inputs, each with a
        // number, so that tells first.
        let there = |row: &DiscoveredDevice, own: &DiscoveredDevice| !another_camera(row, own);
        give(&order, &|row, place| {
            row.id == place.id && place.camera.as_ref().is_none_or(|own| there(row, own))
        });
        give(&order, &|row, place| {
            place.camera.as_ref().is_some_and(|own| at_port(row, own))
        });
        // A port that none of them had: one that is unplugged.
        let unplugged = |row: &DiscoveredDevice, place: &Place| {
            let own = place.camera.as_ref();
            place.identity.is_some()
                && own.is_none_or(|own| there(row, own) || !still_plugged_in(&root, own))
        };
        let pick = |id: &String| self.picks.iter().position(|pick| pick == id);
        order.sort_by_key(|place| pick(&place.id).unwrap_or(usize::MAX));
        // Both cameras of a layout are picked, so there the numbers tell before the order.
        if self.picks.len() > 1 {
            give(&order, &|row, place| {
                row.id == place.id && unplugged(row, place)
            });
        }
        give(&order, &unplugged);
        filled
    }
}

/// The rows of discovery by their IDs, each with its number and the ID of the place it fills.
#[derive(Default)]
pub(in crate::engine) struct Returns(Vec<(String, Option<String>, Option<String>)>);

impl Returns {
    pub(super) fn add(&mut self, row: &DiscoveredDevice, place: Option<&String>) {
        let place = place.cloned();
        self.0.push((row.id.clone(), row.path.clone(), place));
    }

    /// The ID of the place that `row` fills.
    pub(in crate::engine) fn place_of(&self, row: &str) -> Option<&str> {
        let mut rows = self.0.iter();
        rows.find(|(id, ..)| id == row)?.2.as_deref()
    }

    /// Whether another camera than the one in the place `own` has the number `id` now.
    pub(in crate::engine) fn is_taken(&self, id: &str, own: &str) -> bool {
        self.0.iter().any(|(_, number, place)| {
            number.as_deref() == Some(id) && place.as_deref() != Some(own)
        })
    }

    /// Whether `row` is not the return of the camera `id`, whatever identity it reports. A camera
    /// that fills no place can still take over the number of one that is gone.
    pub(in crate::engine) fn is_another(&self, id: &str, row: &str) -> bool {
        self.place_of(row).map_or(row != id, |own| own != id)
    }

    /// The place `from` is known as `to` from now on.
    pub(in crate::engine) fn rename(&mut self, from: &str, to: &str) {
        let places = self.0.iter_mut().filter_map(|(.., own)| own.as_mut());
        for own in places.filter(|own| *own == from) {
            to.clone_into(own);
        }
    }
}

/// Whether `row` is another camera than `camera` that reports the same identity.
fn is_twin(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    let identity = stable_identity(camera);
    identity.is_some() && stable_identity(row) == identity && another_camera(row, camera)
}

impl Inner {
    /// The stream that stands in for passthrough can have had a camera back under another number or
    /// at another port. Before that stream is replaced, what passthrough keeps of its cameras
    /// follows, or the next stream has two places for such a camera. The one that is resumed keeps
    /// the ID that was picked, so if the stream waits for it under another one, it gets that again.
    pub(super) fn follow_stand_in(&mut self) {
        let picks = self.picks();
        let session = self.session.as_mut();
        let Some((session, suspended)) = session.zip(self.intent.suspended_camera.as_deref_mut())
        else {
            return;
        };
        let Some(ctx) = &session.rebind else {
            return;
        };
        let identity = stable_identity(suspended);
        let of_it = |id: &String| identity.is_some() && ctx.identities.get(id) == Some(&identity);
        // The stream has it under the ID of its pick. Another camera can have the picked ID by now.
        let own = picks.first().filter(|own| of_it(own));
        let own = own.unwrap_or(&suspended.id).clone();
        let beside = |camera: &&DiscoveredDevice| camera.id != own && of_it(&camera.id);
        self.intent.passthrough_twins = ctx.known.values().filter(beside).cloned().collect();
        let renamed = ctx.known.get(&own).filter(|_| own != suspended.id).cloned();
        if let Some(camera) = renamed.filter(|_| session.degraded_inputs.contains(&own)) {
            let id = suspended.id.clone();
            session.rename_waiting(&own, &id);
            *suspended = DiscoveredDevice { id, ..camera };
        }
    }
}

impl Engine {
    /// `present` for a recovery pass, and which rows are the return of a camera of the stream.
    /// Another camera on the number of one that is still plugged in is named apart. A camera the
    /// stream lost keeps the number it has, and [`Self::set_aside_taken`] gives it its own place.
    pub(in crate::engine) fn returning_cameras(
        &self,
        present: Vec<DiscoveredDevice>,
    ) -> (Vec<DiscoveredDevice>, Returns) {
        let (name, lost, known) = {
            let inner = self.inner.lock();
            let Some(session) = &inner.session else {
                return (present, Returns::default());
            };
            let known: Vec<_> = session.known_cameras().cloned().collect();
            (inner.own_names(), session.lost_cameras(), known)
        };
        let (mut present, returns) = name(present);
        let returned = |row: &DiscoveredDevice| {
            let own = returns.place_of(&row.id).filter(|own| *own != row.id);
            own.is_some_and(|own| lost.iter().any(|(id, _)| id == own))
        };
        let new: Vec<_> = present
            .iter()
            .filter(|row| !returned(row))
            .cloned()
            .collect();
        let mut taken_from = known.clone();
        taken_from.retain(|camera| taken(&new, camera));
        name_apart(&mut present, &taken_from, &known);
        (present, returns)
    }

    /// `cameras` as the cameras a live rebuild knows are lost, each with the identity
    /// its return is matched by, and the ones to open. None is opened before discovery
    /// lists it, unless a rejoin or a swap had it open just before a settings change
    /// ([`super::Session::reopening_devices`]): the stream that stands in starts with it
    /// degraded, and the ordinary rejoin brings it back. One is the camera whose loss
    /// suspended passthrough, for a rebuild that stands in for that stream; the others
    /// are the cameras the replaced stream had lost, carried by every live rebuild
    /// whatever camera it picks.
    ///
    /// A row that fills the place of a lost one ([`Places::fill`]) under another number is not
    /// opened either, unless it is `picked`: every stored name still means the old ID, and only
    /// the rejoin moves those. Nor is a twin of a lost one that is still plugged in. Both are
    /// taken out of `cameras`, so the new stream has no second record of them. The cameras that
    /// were beside a passed through one are backups now, and are waited for if they are gone too.
    /// A stream that stands in for a layout never opens its first camera.
    pub(in crate::engine) fn split_lost(
        &self,
        origin: StartOrigin,
        picked: Option<&str>,
        cameras: &mut Vec<DiscoveredDevice>,
    ) -> (Vec<(String, Option<String>)>, Vec<DiscoveredDevice>) {
        let (suspended, carried, primary, places, picked) = {
            let inner = self.inner.lock();
            let suspended = inner.intent.suspended_camera.as_deref();
            let suspended = suspended.filter(|_| origin == StartOrigin::Internal);
            let primary = inner.rebuild.layout_primary.clone();
            let mut carried = inner.rebuild.lost.clone();
            let mut waiting: Vec<_> = primary.iter().chain(&carried).cloned().collect();
            let own = suspended.map(|camera| (camera.id.clone(), stable_identity(camera)));
            let own = own.filter(|(own, _)| waiting.iter().all(|(id, _)| id != own));
            carried.extend(own.clone());
            waiting.extend(own);
            let picks = picked.map(str::to_owned).into_iter().collect();
            let identities = &inner.intent.own_ids.identities;
            let places = Places::new(&inner.rebuild.known, &waiting, identities, picks);
            let twins = &inner.intent.passthrough_twins;
            let twins = suspended.map_or(&[][..], |_| twins);
            let places = places.beside(twins);
            // A stored pick is the camera that has a place under that ID. Another one can have the
            // number by now, and is picked only if this change names it.
            let named = |id: &str| inner.rebuild.picked.iter().any(|own| own == id);
            let has_place = |id: &str| places.iter().any(|own| own.id == id);
            let picked = picked.filter(|id| named(id) || !has_place(id));
            (suspended.cloned(), carried, primary, places, picked)
        };
        // The record of the camera passthrough lost is among `cameras`, also while that is gone. So is
        // that of one replugged before its loss was noticed, beside the row it has now: at its port,
        // or at one where the stream knows no camera. Without such a row only the open can tell.
        let suspended = suspended.map(|camera| camera.id);
        let is_known = |row: &DiscoveredDevice| {
            let mut known = places.iter().filter_map(|own| own.camera.as_ref());
            known.any(|own| at_port(row, own))
        };
        let is_elsewhere = |camera: &DiscoveredDevice| {
            let is_it = |row: &DiscoveredDevice| {
                renumbered(row, camera) || is_twin(row, camera) && !is_known(row)
            };
            cameras.iter().any(is_it)
        };
        let is_gone = |camera: &DiscoveredDevice| {
            suspended.as_ref() == Some(&camera.id) && !self.still_committed(camera)
                || attachment_moved(camera) && is_elsewhere(camera)
        };
        let (mut gone, rows): (Vec<_>, Vec<_>) =
            cameras.iter().cloned().partition(|camera| is_gone(camera));
        cameras.clear();
        let filled = places.fill(&rows);
        // A camera listed again under its ID, or picked, is opened as itself instead.
        let listed = |id: &String| {
            rows.iter().zip(&filled).any(|(row, place)| {
                if row.id == *id {
                    place.is_none_or(|own| own.id == *id)
                } else {
                    primary.is_none()
                        && picked == Some(&row.id)
                        && place.is_some_and(|own| own.id == *id)
                }
            })
        };
        gone.retain(|camera| !listed(&camera.id));
        let mut lost: Vec<(String, Option<String>)> = gone
            .iter()
            .map(|camera| (camera.id.clone(), stable_identity(camera)))
            .collect();
        let carried = carried.iter().filter(|(id, _)| !listed(id)).cloned();
        for camera in primary.iter().cloned().chain(carried) {
            if lost.iter().all(|(id, _)| *id != camera.0) {
                lost.push(camera);
            }
        }
        // A twin that fills no place can still take over from a camera that is waited for, unless that
        // one is back already. Beside the one passthrough lost, no other camera was open, so there
        // it is a backup.
        let is_lost = |own: &String| lost.iter().any(|(id, _)| id == own);
        let is_back = |own: &String| filled.iter().flatten().any(|place| place.id == *own);
        let left = |row: &DiscoveredDevice, place: Option<&Place>| {
            let identity = stable_identity(row);
            let takes_over = |(id, own): &(String, Option<String>)| {
                *own == identity && suspended.as_ref() != Some(id) && !is_back(id)
            };
            place.map_or_else(
                || identity.is_some() && lost.iter().any(takes_over),
                |own| own.id != row.id && is_lost(&own.id),
            )
        };
        let open = rows.iter().zip(&filled).filter(|(row, place)| {
            !is_lost(&row.id) && (picked == Some(&row.id) || !left(row, **place))
        });
        let (open, opened): (Vec<_>, Vec<_>) =
            open.map(|(row, place)| (row.clone(), *place)).unzip();
        for twin in places.iter().filter(|own| own.beside) {
            let mut opened = opened.iter().flatten();
            let mut used = open
                .iter()
                .map(|row| &row.id)
                .chain(lost.iter().map(|(id, _)| id));
            if opened.all(|own| !std::ptr::eq(*own, twin)) && used.all(|id| *id != twin.id) {
                lost.push((twin.id.clone(), twin.identity.clone()));
            }
        }
        cameras.extend(gone);
        cameras.extend(open.iter().cloned());
        cameras.sort_by(|left, right| left.id.cmp(&right.id));
        (lost, open)
    }

    /// The cameras discovery lists beside `camera` that report its identity.
    pub(in crate::engine) fn twins_of(&self, camera: &DiscoveredDevice) -> Vec<DiscoveredDevice> {
        let mut twins = self.build_cameras();
        twins.retain(|row| is_twin(row, camera));
        twins
    }

    /// Passthrough has one camera open. This keeps those with its identity that are plugged in
    /// beside it, as `present` has them, until it is unplugged. Only that tells them from its
    /// return on another port.
    pub(in crate::engine) fn note_twins(&self, present: &[DiscoveredDevice]) {
        let passed_through = {
            let inner = self.inner.lock();
            inner.session.as_ref().and_then(|session| {
                let camera = session.passthrough_camera.clone()?;
                let twins = session.passthrough_twins.clone();
                Some((session.session_id.clone(), camera, twins))
            })
        };
        let Some((session_id, camera, mut noted)) = passed_through else {
            return;
        };
        let mut twins: Vec<_> = present
            .iter()
            .filter(|row| is_twin(row, &camera))
            .cloned()
            .collect();
        let root = sysfs_root();
        if twins.is_empty() && noted.is_empty() || !still_plugged_in(&root, &camera) {
            return;
        }
        // The kernel can have given one the number of the open camera.
        name_apart(&mut twins, std::slice::from_ref(&*camera), &noted);
        noted.retain(|twin| {
            still_plugged_in(&root, twin) && twins.iter().all(|row| !at_port(row, twin))
        });
        twins.extend(noted);
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut();
        if let Some(session) = session.filter(|session| session.session_id == session_id) {
            session.passthrough_twins = twins;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one model and serial. No sysfs has it, so none of them is plugged in.
    fn camera(id: &str, port: &str) -> DiscoveredDevice {
        DiscoveredDevice {
            serial: Some("S".into()),
            ..DiscoveredDevice::video("camera", id)
        }
        .with_physical_group_id(port)
    }

    /// The places `rows` fill once `main` at port 1 and `spare` at port 2 are lost, with `input`,
    /// the second input of that one.
    fn filled(picks: &[&str], rows: &[(&str, &str)]) -> Vec<Option<String>> {
        let known = [
            camera("spare", "usb:2"),
            camera("input", "usb:2"),
            camera("main", "usb:1"),
        ];
        let lost = known
            .each_ref()
            .map(|own| (own.id.clone(), stable_identity(own)));
        let picks = picks.iter().map(|id| (*id).to_string()).collect();
        let places = Places::new(&known, &lost, &BTreeMap::new(), picks);
        let places = places.beside(&[camera("beside", "usb:3"), camera("old", "usb:2")]);
        let rows: Vec<_> = rows.iter().map(|(id, port)| camera(id, port)).collect();
        let filled = places.fill(&rows).into_iter();
        filled.map(|own| Some(own?.id.clone())).collect()
    }

    /// The table of the rule, for cameras that only their ports tell apart.
    #[test]
    fn a_returned_camera_fills_the_place_the_rule_gives_it() {
        let one: &[&str] = &["main"];
        let layout: &[&str] = &["main", "spare"];
        for (picks, rows, places) in [
            // Its own port, under any number.
            (one, vec![("spare", "usb:2")], vec!["spare"]),
            (one, vec![("main", "usb:2")], vec!["spare"]),
            (one, vec![("new", "usb:2")], vec!["spare"]),
            (
                one,
                vec![("main", "usb:2"), ("spare", "usb:1")],
                vec!["spare", "main"],
            ),
            // The other input of one USB device, alone.
            (one, vec![("input", "usb:2")], vec!["input"]),
            // The port of one that was beside a passed through camera.
            (one, vec![("main", "usb:3")], vec!["beside"]),
            // Another port: the pick first, then the other one.
            (one, vec![("new", "usb:9")], vec!["main"]),
            (one, vec![("spare", "usb:9")], vec!["main"]),
            (
                one,
                vec![("new", "usb:9"), ("other", "usb:8")],
                vec!["main", "spare"],
            ),
            (
                one,
                vec![("spare", "usb:9"), ("main", "usb:8")],
                vec!["spare", "main"],
            ),
            (
                one,
                vec![("spare", "usb:9"), ("main", "usb:1")],
                vec!["spare", "main"],
            ),
            (
                one,
                vec![
                    ("a", "usb:9"),
                    ("b", "usb:8"),
                    ("c", "usb:7"),
                    ("d", "usb:6"),
                    ("e", "usb:5"),
                ],
                vec!["main", "spare", "input", "beside", ""],
            ),
            // A layout goes by the numbers first.
            (layout, vec![("spare", "usb:9")], vec!["spare"]),
            (layout, vec![("main", "usb:9")], vec!["main"]),
            (layout, vec![("new", "usb:9")], vec!["main"]),
        ] {
            let filled_by = |id: &str| (!id.is_empty()).then(|| id.to_string());
            let places: Vec<_> = places.into_iter().map(filled_by).collect();
            assert_eq!(filled(picks, &rows), places, "{picks:?}: {rows:?}");
        }
    }
}
