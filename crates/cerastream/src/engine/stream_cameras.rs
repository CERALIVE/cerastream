//! The cameras of one stream, from Start to Stop, whatever graph runs.
//!
//! Every kind of stream has this one record, passthrough and black standby too. A graph works on
//! it while it runs ([`super::Session::cameras`]). While a change replaces the graph, the record
//! from before the change is in [`super::Inner`], so a graph that fails leaves nothing behind.

use std::collections::BTreeMap;

use cerastream_core::sources::{stable_identity, still_plugged_in, DiscoveredDevice};

use super::capture::resolve::sysfs_root;
use super::capture_resilience::{resolve_operator_active, ActiveIntent};
use super::held_devices::{another_camera, at_port};

/// What the running graph does with a camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// The graph waits for its return.
    Lost,
    /// The graph has no route for it: passthrough opens one camera, black standby none.
    Idle,
}

/// What the stream keeps of one of its cameras.
#[derive(Debug, Clone)]
pub(super) struct Place {
    /// Never changes, whatever number the camera has.
    key: u32,
    /// The ID it is stored and listed under.
    id: String,
    /// What its return is matched by.
    identity: Option<String>,
    /// The camera it had last, to tell that from another one that has its number.
    camera: Option<DiscoveredDevice>,
    state: State,
    /// The ID passthrough was picked under, if the stream that stands in for it has the camera
    /// under another one. Passthrough resumes under this one.
    picked_as: Option<String>,
    /// Discovery lists the camera at another port, but it is not open there yet.
    seen: Option<DiscoveredDevice>,
    /// Where it can be too, because nothing tells it from another camera with its identity.
    maybe: Vec<DiscoveredDevice>,
    /// It was unplugged while the one beside it was passed through. If that one is gone too, a
    /// single camera at this port can be either, and counts as the pick.
    left: bool,
    /// It is the pick, but lacks the size or the rate that is set, so it is open like a backup, or will
    /// be once it is back. The graph does not go back to it while another camera works.
    stands_in: bool,
    /// The operator switched the running stream to it, or named it in a change without having what is set.
    /// So it is the pick in whatever mode it has.
    switched_to: bool,
}

impl Place {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn identity(&self) -> Option<&String> {
        self.identity.as_ref()
    }

    pub(super) fn camera(&self) -> Option<&DiscoveredDevice> {
        self.camera.as_ref()
    }

    /// The camera where it was last. Its port tells which row of discovery it is.
    pub(super) fn last_seen(&self) -> Option<&DiscoveredDevice> {
        self.seen.as_ref().or(self.camera())
    }

    /// Whether `row` is at a port its camera is known to be at, or can be at.
    pub(super) fn can_be(&self, row: &DiscoveredDevice) -> bool {
        let mut ports = self.last_seen().into_iter().chain(&self.maybe);
        ports.any(|own| at_port(row, own))
    }

    pub(super) fn is_lost(&self) -> bool {
        self.state == State::Lost
    }

    pub(super) fn is_open(&self) -> bool {
        self.state == State::Open
    }

    /// Whether it is open in the mode that is set, and not only like a backup.
    pub(super) fn is_back(&self) -> bool {
        self.is_open() && !self.stands_in
    }

    pub(super) fn is_idle(&self) -> bool {
        self.state == State::Idle
    }

    pub(super) fn stored(&self) -> (String, Option<String>) {
        (self.id.clone(), self.identity.clone())
    }
}

/// Discovery lists `camera`, which fills the place of a lost one.
pub(super) struct Sighting {
    place: u32,
    camera: DiscoveredDevice,
    /// It cannot be the pick, or no other camera at all.
    is_sure: bool,
    /// The places of the other cameras with its identity that are unplugged.
    away: Vec<u32>,
}

/// Which cameras are the operator's pick once a graph runs.
pub(super) enum Picks {
    /// It stands in for the operator's stream, so the pick stays.
    Keep,
    /// It is the operator's stream: the camera it goes back to is the pick.
    Home,
    /// It is the operator's layout, with a main camera and an inset.
    Layout([String; 2]),
}

#[derive(Debug, Clone, Default)]
pub(super) struct StreamCameras {
    /// This stream has accepted output axes independent of its camera presets.
    pub(super) program_output: bool,
    /// The graph is a layout, or stands in for one.
    pub(super) for_layout: bool,
    /// The place whose saved family a temporary graph replaced with Auto.
    adapted_from: Option<u32>,
    /// The lost ones are in the order they were lost.
    places: Vec<Place>,
    /// The cameras the operator picked: one, or the main one and the inset of a layout.
    picks: Vec<u32>,
    /// The camera the running graph goes back to. It is the pick, except in a stream that adapted
    /// to a backup.
    home: Option<u32>,
    next_key: u32,
}

impl StreamCameras {
    /// The cameras of a graph that was built: those in `cameras`, each with the identity its
    /// return is matched by. It waits for the `lost` ones and goes back to `home`.
    pub(super) fn of_graph(
        cameras: impl IntoIterator<Item = (String, Option<String>, Option<DiscoveredDevice>)>,
        lost: &[String],
        home: Option<&str>,
    ) -> Self {
        let mut record = Self::default();
        for (id, identity, camera) in cameras {
            record.add(id, identity, camera, State::Open);
        }
        record.set_lost(lost);
        // Until the graph joins a stream, it is its own.
        record.home = home.and_then(|id| record.key_of(id));
        record.picks = record.home.into_iter().collect();
        record
    }

    /// This record while `camera` is passed through. Only that one is open, and every other camera of
    /// the stream keeps its place. The `twins`, which discovery lists beside it with its identity, get
    /// one too. It reads the USB ports, so call it without the engine lock.
    pub(super) fn passing_through(
        &self,
        camera: &DiscoveredDevice,
        twins: Vec<DiscoveredDevice>,
    ) -> Self {
        let root = sysfs_root();
        let identity = stable_identity(camera);
        let mut record = self.clone();
        record.opened(&camera.id, camera);
        record.set_picks(&[&camera.id]);
        record.set_home(Some(&camera.id));
        let filled = record.fill(&twins);
        let own_key = record.key_of(&camera.id);
        let keys: Vec<_> = filled.iter().map(|own| own.map(|own| own.key)).collect();
        for place in record.places.iter_mut().filter(|own| own.id != camera.id) {
            place.state = State::Idle;
            // Another camera can have its number by now, and so its ID.
            place.left = place.identity == identity
                && !keys.contains(&Some(place.key))
                && !place
                    .last_seen()
                    .is_some_and(|own| still_plugged_in(&root, own));
        }
        for (twin, key) in twins.into_iter().zip(keys) {
            let key = key.filter(|_| key != own_key);
            let key = key.unwrap_or_else(|| {
                record.next_key += 1;
                record.next_key - 1
            });
            record.places.retain(|own| own.key != key);
            record.set_aside(&twin.id, &[]);
            record.places.push(Place {
                key,
                id: twin.id.clone(),
                identity: identity.clone(),
                camera: Some(twin),
                state: State::Idle,
                picked_as: None,
                seen: None,
                maybe: Vec::new(),
                left: false,
                stands_in: false,
                switched_to: false,
            });
        }
        record
    }

    /// Another camera has the ID `id` from now on. The place that had it is known by its identity
    /// instead, or by its USB port if it reports none. Its new ID is none of `used`.
    pub(super) fn set_aside(&mut self, id: &str, used: &[String]) -> Option<&Place> {
        let aside = self.name_aside(id, used)?;
        let place = self.place_mut(id)?;
        place.id = aside;
        Some(place)
    }

    /// The ID of the place `id` once another camera has that one.
    pub(super) fn name_aside(&self, id: &str, used: &[String]) -> Option<String> {
        let own = self.place(id)?;
        let port = || own.camera.as_ref()?.physical_group_id.clone();
        let mut aside = own.identity.clone().or_else(port)?;
        // Twins have one identity, and each keeps its own place.
        while self.place(&aside).is_some() || used.contains(&aside) {
            aside.push('\'');
        }
        Some(aside)
    }

    /// This record once `graph` runs. A camera keeps its place by its ID.
    pub(super) fn with_graph(&self, graph: Self, picks: &Picks) -> Self {
        let mut next = Self {
            next_key: self.next_key,
            adapted_from: if matches!(picks, Picks::Keep) {
                self.picks.first().copied()
            } else {
                self.adapted_from
            },
            ..Self::default()
        };
        // Black standby has no camera, but the stream still has all of them.
        if graph.places.is_empty() && matches!(picks, Picks::Keep) {
            next.places.clone_from(&self.places);
            for place in &mut next.places {
                place.state = State::Idle;
            }
            next.picks.clone_from(&self.picks);
            return next;
        }
        let home = graph.home.and_then(|key| graph.by_key(key));
        let home = home.map(|place| place.id.clone());
        for place in graph.places {
            let own = self.place(&place.id);
            let (left, seen, maybe) = (place.left, place.seen, place.maybe);
            next.add(place.id, place.identity, place.camera, place.state);
            let Some(place) = next.places.last_mut() else {
                continue;
            };
            place.left = left;
            // One beside a passed through camera is still where discovery saw it.
            place.seen = seen;
            place.maybe = maybe;
            if let Some(own) = own {
                place.key = own.key;
                place.switched_to = own.switched_to;
                place.picked_as.clone_from(&own.picked_as);
                // One without a camera that left has lost its port to another one.
                if place.camera.is_none() && !left {
                    place.camera.clone_from(&own.camera);
                }
                place.left |= own.left && place.is_lost();
                if place.is_lost() {
                    place.seen.clone_from(&own.seen);
                    place.maybe.clone_from(&own.maybe);
                }
            }
        }
        next.home = home.and_then(|id| next.key_of(&id));
        next.picks = match picks {
            Picks::Keep => self.picks.clone(),
            Picks::Home => next.home.into_iter().collect(),
            Picks::Layout(ids) => ids.iter().filter_map(|id| next.key_of(id)).collect(),
        };
        let open = next.places.iter().filter(|place| place.is_open());
        let open: Vec<_> = open.filter_map(|place| place.camera.clone()).collect();
        open.iter().for_each(|camera| next.take_port(camera));
        // The pick has a place whatever runs.
        for key in &next.picks {
            if let (None, Some(own)) = (next.by_key(*key), self.by_key(*key)) {
                let idle = Place {
                    state: State::Idle,
                    ..own.clone()
                };
                next.places.push(idle);
            }
        }
        next
    }

    fn add(
        &mut self,
        id: String,
        identity: Option<String>,
        camera: Option<DiscoveredDevice>,
        state: State,
    ) {
        self.places.retain(|place| place.id != id);
        self.places.push(Place {
            key: self.next_key,
            id,
            identity,
            camera,
            state,
            picked_as: None,
            seen: None,
            maybe: Vec::new(),
            left: false,
            stands_in: false,
            switched_to: false,
        });
        self.next_key += 1;
    }

    fn by_key(&self, key: u32) -> Option<&Place> {
        self.places.iter().find(|place| place.key == key)
    }

    pub(super) fn place(&self, id: &str) -> Option<&Place> {
        self.places.iter().find(|place| place.id == id)
    }

    /// The graph passes one camera through, and there are others beside it.
    pub(super) fn passes_through(&self) -> bool {
        let open = self.places.iter().filter(|place| !place.is_idle()).count();
        open == 1 && self.places.len() > 1
    }

    fn place_mut(&mut self, id: &str) -> Option<&mut Place> {
        self.places.iter_mut().find(|place| place.id == id)
    }

    fn key_of(&self, id: &str) -> Option<u32> {
        self.place(id).map(|place| place.key)
    }

    /// The lost ones in the order they were lost, then the others by their ID.
    pub(super) fn places(&self) -> impl Iterator<Item = &Place> {
        let lost = self.places.iter().filter(|place| place.is_lost());
        let mut others: Vec<_> = self.places.iter().filter(|own| !own.is_lost()).collect();
        others.sort_by(|left, right| left.id.cmp(&right.id));
        lost.chain(others)
    }

    /// The IDs the stream waits for, in the order it lost them.
    pub(super) fn lost(&self) -> Vec<String> {
        let lost = self.places.iter().filter(|place| place.is_lost());
        lost.map(|place| place.id.clone()).collect()
    }

    pub(super) fn is_lost(&self, id: &str) -> bool {
        self.place(id).is_some_and(Place::is_lost)
    }

    pub(super) fn has_lost(&self) -> bool {
        self.places.iter().any(Place::is_lost)
    }

    /// The lost cameras, each with the identity its return is matched by.
    pub(super) fn lost_cameras(&self) -> Vec<(String, Option<String>)> {
        let lost = self.places.iter().filter(|place| place.is_lost());
        lost.map(Place::stored).collect()
    }

    /// The remembered identity of the camera `id`.
    pub(super) fn identity(&self, id: &str) -> Option<String> {
        self.place(id)?.identity.clone()
    }

    /// The camera behind each ID the graph uses, and the pick. The number of one beside a camera
    /// that is passed through means no camera of the graph.
    pub(super) fn known(&self) -> Vec<DiscoveredDevice> {
        let used = |place: &&Place| !place.is_idle() || self.picks.contains(&place.key);
        let used = self.places.iter().filter(used);
        let known = used.filter_map(|place| {
            Some(DiscoveredDevice {
                id: place.id.clone(),
                ..place.last_seen()?.clone()
            })
        });
        let mut known: Vec<_> = known.collect();
        // Passthrough resumes under this ID, so until then it is no other camera's.
        let picked = self.places.iter().filter_map(|place| {
            let id = place.picked_as.as_ref()?;
            let camera = place.camera.clone().filter(|_| self.place(id).is_none())?;
            Some(DiscoveredDevice {
                id: id.clone(),
                ..camera
            })
        });
        known.extend(picked);
        known.sort_by(|left, right| left.id.cmp(&right.id));
        known
    }

    /// The camera the running graph goes back to.
    pub(super) fn home(&self) -> Option<ActiveIntent> {
        let place = self.by_key(self.home?)?;
        Some(ActiveIntent {
            id: place.id.clone(),
            stable_id: place.identity.clone(),
        })
    }

    pub(super) fn home_id(&self) -> Option<&str> {
        Some(&self.by_key(self.home?)?.id)
    }

    pub(super) fn pick_intent(&self) -> Option<ActiveIntent> {
        let (id, stable_id) = self.pick()?.stored();
        Some(ActiveIntent { id, stable_id })
    }

    /// The operator's pick, or the main camera of a layout.
    pub(super) fn pick(&self) -> Option<&Place> {
        self.by_key(*self.picks.first()?)
    }

    pub(super) fn is_pick(&self, id: &str) -> bool {
        self.key_of(id).is_some_and(|key| self.picks.contains(&key))
    }

    /// The graph lost the camera `id`, and waits for it from now on.
    pub(super) fn lose(&mut self, id: &str) {
        if self.is_lost(id) {
            return;
        }
        let at = self.places.iter().position(|place| place.id == id);
        if let Some(at) = at {
            let place = self.places.remove(at);
            // Rollback can leave the main camera alone. Losing it later should
            // wait for the inset just like losing it during rollback.
            if let [main, inset] = self.picks.as_slice() {
                if place.key == *main && self.home == Some(*main) {
                    self.home = Some(*inset);
                }
            }
            self.places.push(Place {
                state: State::Lost,
                ..place
            });
        } else {
            self.add(id.to_owned(), None, None, State::Lost);
        }
    }

    /// The graph waits for `lost`, in this order, and for no other camera.
    pub(super) fn set_lost(&mut self, lost: &[String]) {
        for place in self.places.iter_mut().filter(|place| place.is_lost()) {
            place.state = State::Open;
        }
        for id in lost {
            self.lose(id);
        }
    }

    /// The graph waits for `camera`, which it did not know.
    pub(super) fn expect(&mut self, camera: &DiscoveredDevice) {
        let identity = stable_identity(camera);
        self.add(
            camera.id.clone(),
            identity,
            Some(camera.clone()),
            State::Lost,
        );
    }

    /// `camera` is open in the place `id`: that one is back, or `camera` took over from it. The
    /// place has the ID of `camera` from now on, and is still the pick if it was.
    pub(super) fn opened(&mut self, id: &str, camera: &DiscoveredDevice) {
        if self.place(id).is_none() {
            self.add(id.to_owned(), None, None, State::Lost);
        }
        self.rename(id, &camera.id);
        self.take_port(camera);
        if let Some(place) = self.place_mut(&camera.id) {
            place.left = false;
            place.stands_in = false;
            place.seen = None;
            place.maybe.clear();
            place.identity = stable_identity(camera);
            place.camera = Some(camera.clone());
            place.state = State::Open;
        }
        // Whichever camera of a layout is back first carries the picture, not a third one.
        let back = self.key_of(&camera.id);
        // A camera open only as a backup cannot reclaim the shot. It
        // must not block the other layout member from replacing a spare.
        let waits = self
            .home
            .and_then(|key| self.by_key(key))
            .is_some_and(|home| !home.is_back() || !self.picks.contains(&home.key));
        if let ([main, inset], Some(key), true) = (self.picks.as_slice(), back, waits) {
            if key == *main || key == *inset {
                self.home = Some(key);
            }
        }
    }

    /// The pick is open as `id`, but only like a backup. One that the operator switched to is wanted as
    /// it is.
    pub(super) fn set_stands_in(&mut self, id: &str) {
        if let Some(place) = self.place_mut(id) {
            place.stands_in = !place.switched_to;
        }
    }

    /// The operator wants the camera `id` in whatever mode it has.
    pub(super) fn wants_as_it_is(&mut self, id: &str) {
        if let Some(place) = self.place_mut(id) {
            place.stands_in = false;
            place.switched_to = true;
        }
    }

    /// Whether `id` is the pick and open only like a backup, or was until it was lost.
    pub(super) fn stands_in(&self, id: &str) -> bool {
        self.place(id).is_some_and(|place| place.stands_in)
    }

    /// What discovery's `rows` tell about where the lost cameras are. It reads the USB ports, so call
    /// it without the engine lock.
    pub(super) fn sightings(&self, rows: &[DiscoveredDevice]) -> Vec<Sighting> {
        let root = sysfs_root();
        let is_away = |own: &&Place| {
            let camera = own.last_seen();
            camera.is_none_or(|own| !still_plugged_in(&root, own))
        };
        let is_pick = |own: &Place| self.picks.contains(&own.key);
        let sighting = |(camera, place): (&DiscoveredDevice, Option<&Place>)| {
            let place = place.filter(|own| own.is_lost() && own.identity.is_some())?;
            let known = place.last_seen().is_some_and(|own| at_port(camera, own));
            if known && !place.left {
                return None;
            }
            let twins = self.places.iter();
            let twins = twins.filter(|own| own.key != place.key && own.identity == place.identity);
            // One that had this port is somewhere else now.
            let had_it = |own: &&Place| own.last_seen().is_some_and(|own| at_port(camera, own));
            let away: Vec<_> = twins.filter(|own| is_away(own) || had_it(own)).collect();
            Some(Sighting {
                place: place.key,
                camera: camera.clone(),
                is_sure: away.is_empty() || !is_pick(place) && !away.iter().any(|own| is_pick(own)),
                away: away.iter().map(|own| own.key).collect(),
            })
        };
        rows.iter()
            .zip(self.fill(rows))
            .filter_map(sighting)
            .collect()
    }

    /// Each place knows where its camera is, before that is open there. While the pick is away too, a
    /// camera can be either, so that is only where it can be. One of two backups that are both away
    /// is as good as the other, but the second one can be at the port of either then.
    pub(super) fn follow(&mut self, sightings: Vec<Sighting>) {
        for sighting in sightings {
            let camera = sighting.camera;
            for place in &mut self.places {
                place.maybe.retain(|own| !at_port(&camera, own));
            }
            let mut lost = self.places.iter_mut().filter(|own| own.is_lost());
            let Some(place) = lost.find(|own| own.key == sighting.place) else {
                continue;
            };
            if !sighting.is_sure {
                place.maybe.push(camera);
                continue;
            }
            let before = place.last_seen().filter(|own| !at_port(&camera, own));
            let before = before.cloned();
            place.maybe.clear();
            place.seen = Some(camera);
            place.left = false;
            for own in &mut self.places {
                if sighting.away.contains(&own.key) {
                    own.maybe.extend(before.clone());
                }
            }
        }
    }

    /// `camera` is open at the port of one that left, so that one gets its place back from any port.
    fn take_port(&mut self, camera: &DiscoveredDevice) {
        for place in self.places.iter_mut().filter(|place| place.left) {
            place
                .camera
                .take_if(|own| own.id != camera.id && at_port(camera, own));
        }
    }

    /// The place `from` has the ID `to` from now on.
    pub(super) fn rename(&mut self, from: &str, to: &str) {
        if from == to || self.place(from).is_none() {
            return;
        }
        self.places.retain(|place| place.id != to);
        if let Some(place) = self.place_mut(from) {
            to.clone_into(&mut place.id);
            if let Some(camera) = place.camera.as_mut() {
                to.clone_into(&mut camera.id);
            }
        }
    }

    /// The operator switched the running stream to `id`. A picture that is no camera is no pick.
    pub(super) fn pick_live(&mut self, id: &str) {
        self.home = self.key_of(id);
        self.picks = self.home.into_iter().collect();
        self.forget_switch();
        self.wants_as_it_is(id);
    }

    pub(super) fn switched_back(&self, id: &str) -> bool {
        self.place(id)
            .is_some_and(|place| place.switched_to && Some(place.key) == self.adapted_from)
    }

    /// A new switch or layout replaces the previous manual choice.
    pub(super) fn forget_switch(&mut self) {
        for place in &mut self.places {
            place.switched_to = false;
        }
    }

    /// The graph goes back to `id` from now on, because its own camera has no place any more.
    pub(super) fn go_home_to(&mut self, id: &str) {
        let home = self.key_of(id);
        let left = std::mem::replace(&mut self.home, home);
        for pick in &mut self.picks {
            if let (true, Some(home)) = (Some(*pick) == left, self.home) {
                *pick = home;
            }
        }
    }

    /// The launch's last check refused another camera, so the graph's own one is decided again: the
    /// `requested` one, or the first of `cameras` that is not lost.
    pub(super) fn restart_home(&mut self, requested: Option<&str>, cameras: &[DiscoveredDevice]) {
        let listed = cameras
            .iter()
            .map(|own| (own.id.clone(), stable_identity(own)));
        let mut ordered: Vec<_> = listed.collect();
        // One known lost without a record waits under its remembered identity.
        let unlisted = self
            .places()
            .filter(|own| cameras.iter().all(|row| row.id != own.id));
        ordered.extend(unlisted.map(Place::stored));
        let home = resolve_operator_active(requested, &ordered, &self.lost());
        self.set_home(home.map(|home| home.id).as_deref());
    }

    #[cfg(test)]
    pub(super) fn set_identity(&mut self, id: &str, identity: Option<String>) {
        if self.place(id).is_none() {
            self.add(id.to_owned(), None, None, State::Open);
        }
        if let Some(place) = self.place_mut(id) {
            place.identity = identity;
        }
    }

    pub(super) fn set_home(&mut self, home: Option<&str>) {
        self.home = home.and_then(|id| self.key_of(id));
    }

    /// The pick is back under another ID, but passthrough resumes it under `picked_as`. False if
    /// `id` is not the pick.
    pub(super) fn resumes_as(&mut self, id: &str, picked_as: &str) -> bool {
        if !self.is_pick(id) {
            return false;
        }
        if let Some(place) = self.place_mut(id) {
            place.picked_as.get_or_insert_with(|| picked_as.to_owned());
        }
        true
    }

    /// The ID passthrough picked its camera under, and the one it has in the stream that stands
    /// in, if that is another one.
    pub(super) fn resumed_name(&self) -> Option<(&str, &str)> {
        let pick = self.pick()?;
        Some((pick.picked_as.as_deref()?, &pick.id))
    }

    /// The ID the pick was picked under.
    pub(super) fn picked_name(&self) -> Option<&str> {
        let pick = self.pick()?;
        Some(pick.picked_as.as_deref().unwrap_or(&pick.id))
    }

    /// Another camera has the ID that passthrough picked its own one under.
    pub(super) fn forget_picked_name(&mut self) {
        for place in &mut self.places {
            place.picked_as = None;
        }
    }

    /// The next graph has the pick under the ID it was picked under.
    pub(super) fn restore_picked_name(&mut self) {
        let names = self.resumed_name();
        if let Some((picked, id)) = names.map(|(to, from)| (to.to_owned(), from.to_owned())) {
            self.rename(&id, &picked);
            self.forget_picked_name();
        }
    }

    /// The places beside the camera that is passed through are those of `seen`.
    pub(super) fn set_beside(&mut self, seen: Self) {
        self.places.retain(|place| !place.is_idle());
        let beside = seen.places.into_iter().filter(Place::is_idle);
        self.places.extend(beside);
        self.next_key = self.next_key.max(seen.next_key);
    }

    /// This record for a build that puts `picked` on air.
    pub(super) fn for_build(mut self, picked: Option<&str>) -> Self {
        self.picks = picked.and_then(|id| self.key_of(id)).into_iter().collect();
        self
    }

    /// The IDs in `numbers` mean whatever camera has that number, not one the stream lost.
    pub(super) fn picked_by_number(mut self, numbers: &[String]) -> Self {
        for place in &mut self.places {
            if place.state != State::Open && numbers.contains(&place.id) {
                place.camera = None;
                place.seen = None;
                place.maybe.clear();
            }
            place.picked_as.take_if(|id| numbers.contains(id));
        }
        self
    }

    /// The picks of a layout, or the one camera of any other stream.
    pub(super) fn set_picks(&mut self, ids: &[&str]) {
        self.picks = ids.iter().filter_map(|id| self.key_of(id)).collect();
    }

    /// The cameras the running graph has a route for.
    pub(super) fn routed(&self) -> Vec<DiscoveredDevice> {
        let routed = self.places.iter().filter(|place| !place.is_idle());
        routed.filter_map(|place| place.camera.clone()).collect()
    }

    /// The path each camera was last opened or listed by, unless it is lost.
    pub(super) fn paths(&self) -> BTreeMap<&str, Option<&String>> {
        let open = self.places.iter().filter(|own| !own.is_lost());
        open.map(|place| {
            (
                place.id.as_str(),
                place.camera().and_then(|own| own.path.as_ref()),
            )
        })
        .collect()
    }

    /// The place each of the `rows` fills, if any. This is the one rule for which returning camera
    /// is which. It reads the USB ports, so call it without the engine lock.
    pub(super) fn fill<'a>(&'a self, rows: &[DiscoveredDevice]) -> Vec<Option<&'a Place>> {
        let root = sysfs_root();
        let identities: Vec<_> = rows.iter().map(stable_identity).collect();
        let mut filled: Vec<Option<&'a Place>> = vec![None; rows.len()];
        let mut order: Vec<&'a Place> = self.places().filter(|place| !place.left).collect();
        let left: Vec<&'a Place> = self.places().filter(|place| place.left).collect();
        let at = |row: &DiscoveredDevice, place: &Place| {
            place.last_seen().is_some_and(|own| at_port(row, own))
        };
        // It is not where it was: no camera is there, or that one fills the place of one that was
        // somewhere else.
        let is_away = |place: &Place, filled: &[Option<&Place>]| {
            place.last_seen().is_none_or(|own| {
                let mut rows = rows.iter().zip(filled);
                let is_another = |by: &Place| !at(own, by);
                !still_plugged_in(&root, own)
                    || rows.any(|(row, by)| at_port(row, own) && by.is_some_and(is_another))
            })
        };
        let mut give =
            |order: &[&'a Place], fits: &dyn Fn(&DiscoveredDevice, &Place, bool) -> bool| {
                for &place in order {
                    if filled.iter().flatten().any(|own| own.key == place.key) {
                        continue;
                    }
                    let away = is_away(place, &filled);
                    let free = (0..rows.len()).filter(|at| {
                        filled[*at].is_none()
                            && identities[*at] == place.identity
                            && fits(&rows[*at], place, away)
                    });
                    // Of several rows, not the one of a camera that left, then the one with its number.
                    let of_another =
                        |row| left.iter().any(|own| own.key != place.key && at(row, own));
                    let last = |at: &usize| (of_another(&rows[*at]), rows[*at].id != place.id);
                    if let Some(at) = free.min_by_key(last) {
                        filled[at] = Some(place);
                    }
                }
            };
        // The camera that was on that port. One USB device can have two inputs, each with a
        // number, so that tells first.
        let there = |row: &DiscoveredDevice, own: &DiscoveredDevice| !another_camera(row, own);
        give(&order, &|row, place, _| {
            row.id == place.id && place.last_seen().is_none_or(|own| there(row, own))
        });
        give(&order, &|row, place, _| at(row, place));
        // A port that none of them had: one that is unplugged.
        let unplugged = |row: &DiscoveredDevice, place: &Place, away: bool| {
            place.identity.is_some()
                && (away || place.last_seen().is_some_and(|own| there(row, own)))
        };
        // Or one at a port where it can be.
        give(&order, &|row, place, away| {
            unplugged(row, place, away) && place.can_be(row)
        });
        let pick = |place: &Place| self.picks.iter().position(|key| *key == place.key);
        order.sort_by_key(|place| pick(place).unwrap_or(usize::MAX));
        // Both cameras of a layout are picked, so there the numbers tell before the order.
        if self.picks.len() > 1 {
            give(&order, &|row, place, away| {
                row.id == place.id && unplugged(row, place, away)
            });
        }
        let (picks, others): (Vec<_>, Vec<_>) =
            order.iter().partition(|place| pick(place).is_some());
        give(&picks, &unplugged);
        give(&left, &|row, place, _| at(row, place));
        give(&others, &unplugged);
        give(&left, &unplugged);
        filled
    }
}
