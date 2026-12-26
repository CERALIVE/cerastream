//! Which returning camera fills which place of the stream. `StreamCameras::fill` is the one rule
//! for it: the recovery pass, every rebuild and `list-devices` ask that.
//!
//! Two cameras of one model can report one serial, or none, so discovery gives them one identity.
//! Only their USB ports tell them apart. A row is the camera that was on its port, under any
//! number and at any USB address. On a port that none with its identity had, it can be any of
//! those that are unplugged, and then the operator's pick comes first. A camera that is still
//! plugged in keeps its place, also while it hangs.

use cerastream_core::sources::{stable_identity, still_plugged_in, DiscoveredDevice};

use super::{another_camera, attachment_moved, name_apart, renumbered, taken};
use crate::engine::capture::resolve::sysfs_root;
use crate::engine::capture_resilience::StartOrigin;
use crate::engine::devices::capture_video_devices;
use crate::engine::stream_cameras::{Place, StreamCameras};
use crate::engine::Engine;

/// The rows of discovery by their IDs, each with its number and the ID of the place it fills.
#[derive(Default)]
pub(in crate::engine) struct Returns(Vec<(String, Option<String>, Option<String>)>);

impl Returns {
    pub(super) fn add(&mut self, row: &DiscoveredDevice, place: Option<&str>) {
        let place = place.map(str::to_owned);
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

/// Whether `row` is a twin of `camera` that is there. The row of one that was replugged can still be
/// in the list beside its new one.
fn is_beside(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    is_twin(row, camera) && !attachment_moved(row)
}

impl Engine {
    /// `present` for a recovery pass, and which rows are the return of a camera of the stream.
    /// Only the record decides that, also for a row with the number of the camera it returns as.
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
            let known = session.cameras.known();
            (inner.own_names(), session.cameras.lost(), known)
        };
        let (mut present, returns) = name(present);
        let returned = |row: &DiscoveredDevice| {
            let own = returns.place_of(&row.id);
            own.is_some_and(|own| lost.iter().any(|id| id == own))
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
    /// A row that fills the place of a lost one (`StreamCameras::fill`) under another number is
    /// not opened either, unless it is `picked`: every stored name still means the old ID, and only
    /// the rejoin moves those. Nor is a twin of a lost one that is still plugged in. Both are
    /// taken out of `cameras`, so the new stream has no second record of them. Every other camera of
    /// the stream that is not opened is waited for too, also one that was only beside a passed
    /// through one. If another camera has its ID now, it waits under another one
    /// (`StreamCameras::set_aside`), unless it is the `requested` one: that camera takes over.
    /// A stream that stands in for a layout never opens its first camera.
    pub(in crate::engine) fn split_lost(
        &self,
        origin: StartOrigin,
        requested: Option<&str>,
        cameras: &mut Vec<DiscoveredDevice>,
    ) -> (Vec<(String, Option<String>)>, Vec<DiscoveredDevice>) {
        let (suspended, carried, primary, places, picked) = {
            let inner = self.inner.lock();
            let cameras = inner.cameras();
            let suspended = inner.suspended_pick();
            let suspended = suspended.filter(|_| origin == StartOrigin::Internal);
            let primary = inner.rebuild.layout_primary.as_ref();
            let primary = primary.map(|id| (id.clone(), cameras.identity(id)));
            let mut carried = cameras.lost_cameras();
            let own = suspended.map(Place::stored);
            let own = own.filter(|(own, _)| {
                let mut waiting = primary.iter().chain(&carried);
                waiting.all(|(id, _)| id != own)
            });
            carried.extend(own);
            let picked = requested;
            // A stored pick is the camera that has a place under that ID. Another one can have the
            // number by now, and is picked only if this change names it.
            let named = |id: &str| inner.rebuild.picked.iter().any(|own| own == id);
            let picked = picked.filter(|id| named(id) || cameras.place(id).is_none());
            let places = cameras.clone().picked_by_number(&inner.rebuild.picked);
            let suspended = suspended.map(|own| own.id().to_owned());
            (suspended, carried, primary, places, picked)
        };
        let places = places.for_build(requested);
        // The record of the camera passthrough lost is among `cameras`, also while that is gone. So is
        // that of one replugged before its loss was noticed, beside the row it has now: at its port,
        // or at one where the stream knows no camera. Without such a row only the open can tell.
        let is_known = |row: &DiscoveredDevice| places.places().any(|own| own.can_be(row));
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
                    place.is_none_or(|own| own.id() == id)
                } else {
                    primary.is_none()
                        && picked == Some(&row.id)
                        && place.is_some_and(|own| own.id() == id)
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
        let is_lost = |own: &str| lost.iter().any(|(id, _)| id == own);
        let is_back = |own: &str| filled.iter().flatten().any(|place| place.id() == own);
        let left = |row: &DiscoveredDevice, place: Option<&Place>| {
            let identity = stable_identity(row);
            let takes_over = |(id, own): &(String, Option<String>)| {
                *own == identity && suspended.as_ref() != Some(id) && !is_back(id)
            };
            place.map_or_else(
                || identity.is_some() && lost.iter().any(takes_over),
                |own| own.id() != row.id && is_lost(own.id()),
            )
        };
        let open = rows.iter().zip(&filled).filter(|(row, place)| {
            !is_lost(&row.id) && (picked == Some(&row.id) || !left(row, **place))
        });
        let (open, opened): (Vec<_>, Vec<_>) =
            open.map(|(row, place)| (row.clone(), *place)).unzip();
        let mut used: Vec<_> = open.iter().map(|row| row.id.clone()).collect();
        for place in places.places() {
            let mut opened = opened.iter().flatten();
            let waits = lost.iter().any(|(id, _)| id == place.id());
            if waits || opened.any(|own| std::ptr::eq(*own, place)) {
                continue;
            }
            if used.iter().all(|id| id != place.id()) {
                lost.push(place.stored());
                continue;
            }
            // The camera with the number of the unplugged one that was picked takes over from it.
            if requested == Some(place.id()) {
                continue;
            }
            let mut inner = self.inner.lock();
            let aside = inner.rebuild.cameras.set_aside(place.id(), &used);
            if let Some(aside) = aside.map(Place::stored) {
                used.push(aside.0.clone());
                lost.push(aside);
            }
        }
        cameras.extend(gone);
        cameras.extend(open.iter().cloned());
        cameras.sort_by(|left, right| left.id.cmp(&right.id));
        (lost, open)
    }

    /// The record of the stream's cameras once `camera` is passed through.
    pub(in crate::engine) fn passing_through(&self, camera: &DiscoveredDevice) -> StreamCameras {
        let mut twins = self.build_cameras();
        twins.retain(|row| is_beside(row, camera));
        let record = self.inner.lock().cameras().clone();
        record.passing_through(camera, twins)
    }

    /// [`Self::see`], just before a change closes the stream. That must not wait for discovery. If
    /// it is busy, what the last recovery pass saw has to do.
    pub(in crate::engine) fn see_now(&self) {
        let Ok(registry) = self.device_registry.try_lock() else {
            return;
        };
        let present = capture_video_devices(&registry);
        drop(registry);
        self.see(&present);
    }

    /// The record learns where the cameras of the stream are that are not open, from discovery's
    /// `present`. That tells them apart later, when another one is unplugged as well. Every recovery
    /// pass does this, and every change before it closes the stream.
    ///
    /// Passthrough has one camera open. Those with its identity have a place beside it until it is
    /// unplugged. Any other stream knows the port of a lost camera before it is open again.
    pub(in crate::engine) fn see(&self, present: &[DiscoveredDevice]) {
        let stream = {
            let inner = self.inner.lock();
            inner.session.as_ref().map(|session| {
                let camera = session.passthrough_camera.clone();
                (session.session_id.clone(), camera, session.cameras.clone())
            })
        };
        let Some((session_id, camera, record)) = stream else {
            return;
        };
        let Some(camera) = camera else {
            let sightings = record.sightings(present);
            let mut inner = self.inner.lock();
            let session = inner.session.as_mut();
            if let Some(session) = session.filter(|session| session.session_id == session_id) {
                session.cameras.follow(sightings);
            }
            return;
        };
        let mut twins: Vec<_> = present
            .iter()
            .filter(|row| is_beside(row, &camera))
            .cloned()
            .collect();
        let beside = record.places().filter(|own| own.is_idle());
        let noted: Vec<_> = beside.filter_map(Place::camera).cloned().collect();
        let alone = twins.is_empty() && record.places().all(Place::is_open);
        // One that was replugged has been away. A camera that is gone now was not unplugged beside it.
        let stayed = !attachment_moved(&camera) && still_plugged_in(&sysfs_root(), &camera);
        if alone || !stayed {
            return;
        }
        // The kernel can have given one the number of the open camera.
        name_apart(&mut twins, std::slice::from_ref(&*camera), &noted);
        let seen = record.passing_through(&camera, twins);
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut();
        if let Some(session) = session.filter(|session| session.session_id == session_id) {
            session.cameras.set_beside(seen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::stream_cameras::StreamCameras;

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
        // One more that is not lost.
        let known = [
            camera("spare", "usb:2"),
            camera("input", "usb:2"),
            camera("main", "usb:1"),
            camera("beside", "usb:3"),
        ];
        let lost = ["spare", "input", "main"].map(str::to_owned);
        let cameras = known.map(|own| (own.id.clone(), stable_identity(&own), Some(own)));
        let mut places = StreamCameras::of_graph(cameras, &lost, None);
        places.set_picks(picks);
        let rows: Vec<_> = rows.iter().map(|(id, port)| camera(id, port)).collect();
        let filled = places.fill(&rows).into_iter();
        filled.map(|own| Some(own?.id().to_owned())).collect()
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
