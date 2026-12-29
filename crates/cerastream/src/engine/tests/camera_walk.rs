//! Random sequences of what can happen to the cameras of a stream: plugged in, unplugged, moved to
//! another USB port, dropped by a hub or hung, with settings changes and the engine's own rebuilds
//! in between. After each of them the stream must have one place for each camera, wait for none
//! that is there, and keep a working cover if the automatic return lacks the program mode.
//! In half of them the operator also stops the stream and starts it again.
//! In between, cameras are plugged in and out, the preview opens them,
//! and discovery has them back one by one or knows nothing of it yet. No camera may be listed twice
//! then, and the Start must put the listed camera it names on air, with the others as its backups.
//!
//! `CERASTREAM_CAMERA_WALKS` runs that many sequences of each kind in each test instead of [`WALKS`].

use std::collections::BTreeSet;

use super::change_presence::{discovery_lists, run_queued};
use super::number_taken::stops_sending;
use super::*;
use crate::engine::held_devices::Closed;
use crate::engine::stream_cameras::Place;
use cerastream_ipc::messages::{ChangeConfigResult, ConfigChangePhase, VideoPassthrough};
use cerastream_ipc::start_attempt::StartAttemptId;

/// The sequences each test runs. A sequence depends on its number alone.
const WALKS: u64 = 6;
/// The sequences from this number on also stop and start the stream.
const WITH_RESTARTS: u64 = 2_000_000;
const PARTS: u64 = 8;
const START_SIZE: &str = "1920x1080";
const PORTS: [&str; 7] = ["5-1", "7-1", "8-1", "6-1", "9-1", "4-1", "3-1"];

pub(in crate::engine::tests) struct Random(u64);

impl Random {
    pub(in crate::engine::tests) fn new(seed: u64) -> Self {
        let mut random = Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        // The first numbers of close seeds are close too.
        for _ in 0..4 {
            random.below(2);
        }
        random
    }

    pub(in crate::engine::tests) fn below(&mut self, limit: usize) -> usize {
        for shift in [13, -7, 17] {
            self.0 ^= if shift > 0 {
                self.0 << shift
            } else {
                self.0 >> -shift
            };
        }
        (self.0 >> 11) as usize % limit
    }

    pub(in crate::engine::tests) fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub(in crate::engine::tests) fn one_of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }
}

struct Camera {
    name: char,
    home: &'static str,
    port: &'static str,
    /// The port it was on when discovery last listed it.
    seen: &'static str,
    number: usize,
    plugged: bool,
    /// It was there when discovery last looked.
    listed: bool,
    hangs: bool,
    /// It hangs, and discovery does not list it either.
    no_node: bool,
    /// The stream has a place for it: it was there when the stream was built, it is a backup of the
    /// one that is passed through, or it was opened as nothing else was left.
    joined: bool,
    /// It was unplugged while its twin was passed through.
    left: bool,
    /// The port it had before it came back at another one, with its twin away too, until the stream
    /// has it open again. A twin at that port looks as if it was this one.
    came_from: Option<&'static str>,
    /// It was plugged into the port of a twin that was away, or that one into its own. The stream
    /// takes one for the other from then on, also if the operator picks it only later.
    mistaken: bool,
    row: DiscoveredDevice,
}

impl Camera {
    fn works(&self) -> bool {
        self.plugged && !self.hangs
    }

    fn has_node(&self) -> bool {
        self.plugged && !self.no_node
    }

    /// D is the only one with a serial of its own.
    fn is_twin(&self) -> bool {
        self.name != 'D'
    }

    // Every listed mode is 30 fps. The replay source can also negotiate unlisted sizes.
    fn listed_size(&self) -> &'static str {
        if self.is_twin() {
            START_SIZE
        } else {
            "852x480"
        }
    }
}

// Start and an edit during suspension try the requested mode first.
// A subsequent encoded Apply ranks the returning camera's listed modes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReturnRoute {
    Converted,
    Suspended,
    Strict,
}

/// The cameras as they are, whatever the engine makes of it.
struct Bench {
    engine: Arc<Engine>,
    cameras: Vec<Camera>,
    /// The operator's.
    pick: usize,
    manual: bool,
    route: ReturnRoute,
    reopened: Option<Instant>,
    output: &'static str,
    passthrough: Option<VideoPassthrough>,
    /// Physical camera, not a reusable video number or the graph's active input.
    cover: Option<usize>,
    owner: Option<StartAttemptId>,
    /// The USB ports cannot tell any more which of the twins is the pick, or a camera that is new
    /// to the stream took over from it.
    undecidable: bool,
    /// A camera that is new to the stream took the place of an unplugged one.
    taken_over: bool,
    /// The operator also stops and starts the stream.
    restarts: bool,
    /// The cameras whose node discovery has listed. It drops such a row only once the node is gone.
    has_row: Vec<usize>,
    /// What an event itself has shown to be wrong.
    wrong: Result<(), String>,
    /// The stream the cameras have joined.
    stream: String,
    now: Instant,
    address: u32,
    log: Vec<String>,
}

impl Bench {
    async fn start(fixture: &Fixture, random: &mut Random) -> Self {
        let world = Self::prepare(fixture, random.chance(60), random.chance(25));
        let (params, mode) = request(random, A);
        world.launch(params, mode).await
    }

    fn prepare(fixture: &Fixture, with_d: bool, with_e: bool) -> Self {
        let first = bench(fixture.root());
        let camera = |name, home, number| Camera {
            name,
            home,
            port: home,
            seen: home,
            number,
            plugged: name == 'A',
            listed: name == 'A',
            hangs: false,
            no_node: false,
            joined: false,
            left: false,
            came_from: None,
            mistaken: false,
            row: first.clone(),
        };
        let mut cameras = vec![camera('A', "5-1", 2), camera('C', "7-1", 3)];
        cameras.extend(with_d.then(|| camera('D', "8-1", 6)));
        cameras.extend(with_e.then(|| camera('E', "6-1", 4)));
        let mut world = Self {
            engine: Arc::new(engine_with(fixture, Vec::new())),
            cameras,
            pick: 0,
            manual: false,
            route: ReturnRoute::Strict,
            reopened: None,
            output: START_SIZE,
            passthrough: None,
            cover: None,
            owner: None,
            undecidable: false,
            taken_over: false,
            restarts: false,
            has_row: Vec::new(),
            wrong: Ok(()),
            stream: String::new(),
            now: Instant::now(),
            address: 20,
            log: Vec::new(),
        };
        world.cameras[0].row = world.row(0);
        for at in 1..world.cameras.len() {
            let (home, number) = (world.cameras[at].home, world.cameras[at].number);
            world.plug_in(at, home, number);
        }
        world.list();
        world
    }

    async fn launch(self, params: StartParams, mode: &str) -> Self {
        let mut world = self;
        let started = world.engine.start(params.clone()).await;
        started.expect("the Start streams A");
        world.owner = Some(world.engine.inner.lock().current_stream().unwrap().0);
        world.passthrough = params.video_passthrough;
        world.engine.force_known_good(params);
        let names: String = world.cameras.iter().map(|camera| camera.name).collect();
        world.log.push(format!("{names} {mode}:"));
        world.join();
        world
    }

    /// Which cameras have a place in the stream, once that can have been replaced.
    fn join(&mut self) {
        let (stream, passed_through) = {
            let inner = self.engine.inner.lock();
            let has_cameras =
                |own: &&Session| own.rebind.is_some() || own.passthrough_camera.is_some();
            let Some(session) = inner.session.as_ref().filter(has_cameras) else {
                return;
            };
            // A camera whose place another one took is a new one once it is back.
            for camera in &mut self.cameras {
                let port = &camera.row.physical_group_id;
                let is_it = |own: &DiscoveredDevice| {
                    own.physical_group_id == *port && own.serial == camera.row.serial
                };
                let mut places = session.cameras.places().filter_map(Place::camera);
                camera.joined &= !self.taken_over || camera.plugged || places.any(is_it);
            }
            let passed_through = session.passthrough_camera.is_some();
            (session.session_id.clone(), passed_through)
        };
        let replaced = self.stream != stream;
        let open = self.open();
        if replaced {
            // A rebuild (including rollback) can reopen the pick before the next
            // simulated tick. Keep that attachment's actual construction or carried time.
            let pick = open.iter().find(|(_, at)| *at == Some(self.pick));
            self.reopened = pick.and_then(|(id, _)| {
                let inner = self.engine.inner.lock();
                let ctx = inner.session.as_ref()?.rebind.as_ref()?;
                ctx.committed_at.get(id).copied()
            });
        }
        let is_open = open.iter().any(|(_, own)| own.is_some());
        // Passthrough gives its own camera and the twins beside it a place. The others keep theirs.
        let own = open.iter().find_map(|(_, own)| *own).unwrap_or(self.pick);
        let own_is_twin = self.cameras[own].is_twin();
        for (at, camera) in self.cameras.iter_mut().enumerate() {
            let is_there = camera.plugged && camera.listed;
            let is_beside = at == own || camera.is_twin() && own_is_twin;
            if replaced && !passed_through || passed_through && is_open && is_beside {
                camera.joined |= is_there;
            }
            if passed_through && is_open {
                camera.left = is_beside && !camera.plugged;
            }
        }
        for at in open.into_iter().filter_map(|(_, own)| own) {
            let camera = &mut self.cameras[at];
            (camera.joined, camera.left, camera.came_from) = (true, false, None);
        }
        self.stream = stream;
    }

    fn row(&self, at: usize) -> DiscoveredDevice {
        let camera = &self.cameras[at];
        let port = camera.port;
        let interface = root().join(format!("sys/devices/usb{}/{port}/{port}:1.0", &port[..1]));
        let id = format!("/dev/video{}", camera.number);
        let mut row = discovered(&id, port, &interface);
        if camera.is_twin() {
            row.serial = Some("UVC_Camera_twin".into());
            return row;
        }
        row.serial = Some("UVC_Camera_other".into());
        let entry = CapsEntry::new("video/x-h264")
            .dims(852, 480)
            .framerate("30/1");
        row.with_caps(CapsSummary::from_entries(std::slice::from_ref(&entry)))
            .with_caps_entries(vec![entry])
    }

    fn plug_in(&mut self, at: usize, port: &'static str, number: usize) {
        self.address += 1;
        let serial = if self.cameras[at].is_twin() {
            SERIAL
        } else {
            "K1L2M3N4O5"
        };
        plug(
            port,
            &port[..1],
            self.address.to_string().leak(),
            serial,
            false,
        );
        // In the older sequences discovery gives another one of the two a new number.
        let others = self.with_a_node().into_iter();
        let used: Vec<_> = others.map(|own| self.cameras[own].number).collect();
        let is_free = |own: &usize| !self.restarts || !used.contains(own);
        let number = [number].into_iter().chain(2..).find(is_free).unwrap();
        let camera = &mut self.cameras[at];
        (camera.port, camera.number) = (port, number);
        (camera.plugged, camera.listed) = (true, false);
        (camera.hangs, camera.no_node) = (false, false);
        self.cameras[at].row = self.row(at);
        self.has_row.retain(|own| *own != at);
    }

    fn unplug(&mut self, at: usize) {
        let port = self.cameras[at].port;
        std::fs::remove_file(root().join("sys/bus/usb/devices").join(port)).unwrap();
        let device = format!("sys/devices/usb{}/{port}", &port[..1]);
        leaves_sysfs(&root().join(device));
        self.leaves_the_bus(at);
        let camera = &mut self.cameras[at];
        (camera.plugged, camera.hangs, camera.no_node) = (false, false, false);
    }

    fn leaves_the_bus(&mut self, at: usize) {
        if at == self.pick || self.cover == Some(at) {
            self.reopened = None;
        }
        if self.cover == Some(at) {
            self.cover = None;
        }
        let port = self.cameras[at].port;
        a_on_the_bus(|units| units.retain(|unit| unit.port != port));
    }

    fn cameras_that(&self, is: impl Fn(&Camera) -> bool) -> Vec<usize> {
        let all = 0..self.cameras.len();
        all.filter(|at| is(&self.cameras[*at])).collect()
    }

    /// The cameras the stream has open, by the ID it knows each by. One that was unplugged since
    /// is none of them.
    fn open(&self) -> Vec<(String, Option<usize>)> {
        let inner = self.engine.inner.lock();
        let Some(session) = &inner.session else {
            return Vec::new();
        };
        let held = session.held_devices().into_iter();
        held.map(|held| {
            let is = |camera: &Camera| {
                camera.plugged && camera.row.usb_attachment == held.usb_attachment
            };
            (held.id, self.cameras.iter().position(is))
        })
        .collect()
    }

    /// Discovery lists every camera that has a node and is not open.
    fn list(&mut self) {
        self.join();
        let rows = self.rows();
        self.has_row = self.with_a_node();
        self.engine_sees();
        discovery_lists(&self.engine, rows);
    }

    /// The camera that the preview has open.
    fn previewed(&self) -> Option<usize> {
        let held = self.engine.preview_leg.held_device()?;
        let is_it =
            |camera: &Camera| camera.plugged && camera.row.usb_attachment == held.usb_attachment;
        self.cameras.iter().position(is_it)
    }

    /// The cameras that nobody has open. An open one has no node.
    fn with_a_node(&self) -> Vec<usize> {
        let mut open: Vec<_> = self.open().into_iter().map(|(_, own)| own).collect();
        open.push(self.previewed());
        let mut cameras = self.cameras_that(Camera::has_node);
        cameras.retain(|at| !open.contains(&Some(*at)));
        cameras
    }

    /// The kernel gives no number twice, and has no other nodes than these.
    fn rows(&mut self) -> Vec<DiscoveredDevice> {
        let nodes = root().join("sys/class/video4linux");
        std::fs::remove_dir_all(&nodes).unwrap();
        std::fs::create_dir_all(&nodes).unwrap();
        let mut used = Vec::new();
        let mut rows = Vec::new();
        for at in self.with_a_node() {
            if used.contains(&self.cameras[at].number) {
                self.cameras[at].number = (2..).find(|number| !used.contains(number)).unwrap();
            }
            self.cameras[at].row = self.row(at);
            used.push(self.cameras[at].number);
            rows.push(self.cameras[at].row.clone());
        }
        rows
    }

    /// The ID `list-devices` has for the camera.
    fn listed_as(&self, at: usize) -> Option<String> {
        let unit = &self.cameras[at].row.usb_attachment;
        let mut rows = self.engine.present_devices().into_iter();
        rows.find(|row| row.usb_attachment == *unit)
            .map(|row| row.id)
    }

    /// A camera that the stream never had gets the place of an unplugged one if it is a twin of it
    /// or has its number. That one is a new camera then, once it is back.
    fn new_ones_take_over(&mut self) {
        let unplugged = self.open().into_iter().filter(|(_, own)| own.is_none());
        let mut free: Vec<_> = unplugged.map(|(id, _)| id).collect();
        let twin_is_away = {
            let inner = self.engine.inner.lock();
            let Some(session) = &inner.session else {
                return;
            };
            free.extend(session.cameras.lost().iter().cloned());
            // One that discovery sees at another port only now is no better known than the new one.
            let is_away = |camera: &Camera| !camera.plugged || camera.port != camera.seen;
            let twin_is_away =
                |camera: &Camera| camera.is_twin() && camera.joined && is_away(camera);
            self.cameras.iter().any(twin_is_away)
        };
        let is_new = |camera: &Camera| {
            let takes_over = camera.is_twin() && twin_is_away || free.contains(&camera.row.id);
            camera.plugged && !camera.joined && takes_over
        };
        if self.cameras.iter().any(is_new) {
            self.taken_over = true;
            self.undecidable |= !self.cameras[self.pick].plugged;
        }
    }

    /// Which twin is which, by the rule: the one at the port of a place, then the pick. A backup
    /// that moved while the pick is away takes its place, and so does the pick that of a backup if
    /// it is at the port of that one.
    fn engine_sees(&mut self) {
        self.new_ones_take_over();
        let moved = |camera: &Camera| camera.plugged && camera.port != camera.seen;
        let twins = self.cameras_that(Camera::is_twin);
        for &at in &twins {
            let port = self.cameras[at].port;
            let is_its_port = |own: &usize| {
                let own = &self.cameras[*own];
                own.joined && own.name != self.cameras[at].name && own.seen == port
            };
            let own = twins.iter().copied().find(is_its_port);
            if let Some(own) = own.filter(|_| moved(&self.cameras[at])) {
                (self.cameras[at].mistaken, self.cameras[own].mistaken) = (true, true);
            }
        }
        self.undecidable |= self.cameras[self.pick].mistaken;
        if self.cameras[self.pick].is_twin() {
            let twin_is_away = twins.iter().any(|at| !self.cameras[*at].plugged);
            let pick = &mut self.cameras[self.pick];
            if moved(pick) && twin_is_away {
                pick.came_from = Some(pick.seen);
            }
            let pick = &self.cameras[self.pick];
            let mut others = twins.iter().filter(|at| **at != self.pick);
            self.undecidable |= others.any(|at| {
                let other = &self.cameras[*at];
                let pick_is_away = !pick.plugged || moved(pick);
                // One that the stream does not know fits the picked one's place too.
                let is_new = other.plugged && !other.joined;
                // Alone in its port, one that left can be the pick too.
                let alone = other.left && other.plugged && !pick.plugged;
                (moved(other) || is_new) && pick_is_away
                    || moved(pick) && pick.port == other.seen
                    || other.plugged && pick.came_from == Some(other.port)
                    || alone
            });
        }
        let pick_is_there = self.cameras[self.pick].plugged;
        for camera in &mut self.cameras {
            camera.listed = camera.has_node();
            if !camera.listed {
                continue;
            }
            camera.seen = camera.port;
            // Listed beside the pick, it is known from now on.
            camera.left &= !pick_is_there;
        }
    }

    /// A passed through camera is lost, and a change is undone before it is back. It is passed
    /// through again after that.
    async fn is_lost_in_an_undone_change(&mut self, random: &mut Random) -> Result<(), String> {
        let is_passed_through = |world: &Self| {
            let inner = world.engine.inner.lock();
            let session = inner.session.as_ref();
            session.is_some_and(|own| own.passthrough_camera.is_some())
        };
        // D would be scaled, so its change is not undone.
        let undone = self.cameras.iter().all(Camera::is_twin);
        let open = self.open().first().and_then(|(_, own)| *own);
        let Some(at) = open.filter(|_| undone && is_passed_through(self)) else {
            return Ok(());
        };
        self.log.push("| lost in a change".into());
        if random.chance(50) {
            self.leaves_the_bus(at);
            self.cameras[at].hangs = true;
            self.cameras[at].no_node = random.chance(50);
        } else {
            self.unplug(at);
        }
        self.notice().await;
        self.pass(1).await?;
        self.change(random, "1280x720").await;
        self.has_one_place_each()?;
        if self.cameras[at].plugged {
            self.unplug(at);
        }
        self.plug_in(at, self.cameras[at].port, 2 + random.below(6));
        self.settle().await?;
        self.is_right()?;
        if !is_passed_through(self) {
            return Err("passthrough did not come back".into());
        }
        Ok(())
    }

    /// The engine notices every open camera that sends no more.
    async fn notice(&mut self) {
        self.choose_cover();
        for (id, own) in self.open() {
            if own.is_some_and(|at| self.cameras[at].works()) {
                continue;
            }
            let passed_through = {
                let inner = self.engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                session.passthrough_camera.is_some()
            };
            if passed_through {
                self.list();
                super::lost_together::passthrough_fails(&self.engine).await;
                self.route = ReturnRoute::Suspended;
                self.join();
                return;
            }
            stops_sending(&self.engine, &id);
        }
    }

    /// A recovery pass, and what the engine does by itself `seconds` later.
    async fn pass(&mut self, seconds: u64) -> Result<(), String> {
        self.list();
        self.choose_cover();
        {
            let mut inner = self.engine.inner.lock();
            let session = inner.session.as_mut().expect("a stream");
            if let Some(ctx) = session.rebind.as_mut() {
                let now = self.now;
                ctx.test_clock = Some(Arc::new(move || now));
            }
        }
        // Even a listed match can finish dwell between edits, before settle().
        // A suspended graph instead owes a separate Resume or Restore.
        let returning = self.cover.filter(|&cover| {
            !self.manual
                && !self.undecidable
                && self.cameras[self.pick].works()
                && (self.cameras[self.pick].listed_size() != self.output
                    || (self.open().iter().any(|(_, at)| *at == Some(cover))
                        && self.engine.inner.lock().intent.projection_kind().is_none()))
        });
        if let Some(cover) = returning {
            self.check_encoded(cover)?;
        }
        let was_open = self.open().iter().any(|(_, at)| *at == Some(self.pick));
        recovery_pass(&self.engine);
        self.join();
        if let Some(cover) = returning {
            self.check_return(cover, was_open)?;
        }
        self.now += Duration::from_secs(seconds);
        self.engine.passthrough_suspend_tick_at(self.now);
        self.engine.rate_adapt_tick_at(self.now);
        let pending = {
            let inner = self.engine.inner.lock();
            inner.intent.pending.as_ref().map(|request| request.kind)
        };
        if let Some(kind) = pending {
            self.list();
            let before = self.stream.clone();
            self.log.push("rebuilt".into());
            run_queued(&self.engine).await;
            self.join();
            if self.stream != before && !self.undecidable {
                self.check_rebuild(kind)?;
            }
        }
        Ok(())
    }

    fn check_rebuild(&mut self, kind: TransitionKind) -> Result<(), String> {
        let projection = self.engine.inner.lock().intent.projection_kind();
        match (kind, projection, self.cover) {
            (TransitionKind::Adapt, Some(TransitionKind::Adapt), Some(cover)) => {
                self.check_encoded_at(cover, self.cameras[cover].listed_size())?;
            }
            (TransitionKind::Restore, None, _) => {
                if self.returning_behind_cover().is_some() && !self.strict_replay() {
                    return Err("restore displaced a working cover without the set mode".into());
                }
                self.check_encoded(self.pick)?;
                self.cover = None;
                self.reopened = None;
            }
            (TransitionKind::Resume, None, _) => {
                let camera = &self.cameras[self.pick];
                let id = self.listed_as(self.pick).expect("resumed camera");
                super::lost_together::assert_route(
                    &self.engine,
                    crate::engine::SessionMode::Passthrough,
                    (&id, camera.port),
                );
                self.route = ReturnRoute::Strict;
                self.cover = None;
                self.reopened = None;
            }
            _ => {} // A queued attempt or fallback does not prove a return.
        }
        Ok(())
    }

    async fn settle(&mut self) -> Result<(), String> {
        self.notice().await;
        // The engine tries a camera that hung again after half a minute at the latest.
        for seconds in [5, 5, 5, 40, 40, 40, 5, 5] {
            self.pass(seconds).await?;
        }
        if self.cameras[self.pick].works() && self.returning_behind_cover().is_none() {
            self.cover = None;
        }
        Ok(())
    }

    /// Loss favors a native camera, then discovery order. A later arrival or
    /// resize does not displace the camera that already took the picture.
    fn choose_cover(&mut self) {
        if self.cover.is_none() && !self.cameras[self.pick].works() {
            self.cover = self
                .cameras_that(Camera::works)
                .into_iter()
                .min_by_key(|&at| self.cameras[at].listed_size() != self.output);
        }
    }

    // Only the physical open starts dwell. Neither the winner nor its negotiated
    // size decides whether this fixture can supply the strict request.
    fn check_return(&mut self, cover: usize, was_open: bool) -> Result<(), String> {
        let open = self.open().iter().any(|(_, at)| *at == Some(self.pick));
        if open && (self.strict_replay() || self.cameras[self.pick].listed_size() == self.output) {
            {
                let inner = self.engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                let id = self.check_source(session, self.pick);
                assert_eq!(session.cameras.pick().unwrap().id(), id);
                for camera in self.cameras.iter().filter(|c| c.hangs && c.joined) {
                    assert!(session.cameras.places().any(|place| {
                        place.is_lost()
                            && place
                                .camera()
                                .is_some_and(|row| row.usb_attachment == camera.row.usb_attachment)
                    }));
                }
            }
            if !was_open {
                self.reopened = Some(self.now);
            }
            let since = self.reopened.ok_or("open pick has no dwell origin")?;
            if self.now.duration_since(since) >= Duration::from_secs(3) {
                self.check_encoded(self.pick)?;
                let inner = self.engine.inner.lock();
                self.check_source(inner.session.as_ref().unwrap(), cover);
                self.cover = None;
                self.reopened = None;
                return Ok(());
            }
        }
        self.check_encoded(cover)
    }

    fn strict_replay(&self) -> bool {
        self.route == ReturnRoute::Strict
            && MODES.iter().any(|&(media, width, height)| {
                media == "video/x-h264" && format!("{width}x{height}") == self.output
            })
    }

    fn accepted_size(&mut self, size: &'static str) {
        self.route = match self.route {
            ReturnRoute::Suspended if size != self.cameras[self.pick].listed_size() => {
                self.cover = None;
                ReturnRoute::Strict
            }
            ReturnRoute::Suspended => ReturnRoute::Suspended,
            ReturnRoute::Strict | ReturnRoute::Converted => ReturnRoute::Converted,
        };
        self.output = size;
        self.choose_cover();
    }

    fn returning_behind_cover(&self) -> Option<usize> {
        self.cover.filter(|_| {
            !self.manual
                && !self.undecidable
                && self.cameras[self.pick].listed_size() != self.output
        })
    }

    async fn change(&mut self, random: &mut Random, change: &'static str) {
        // Discovery can still have to see what happened last.
        if random.chance(25) {
            self.log.push("late".into());
            // The engine looks at the USB ports before it closes the stream.
            self.join();
        } else {
            self.list();
        }
        self.log.push(change.into());
        let size = serde_json::json!({ "resolution": change });
        let delta = serde_json::from_value(size).unwrap();
        let waited = self.has_passthrough();
        // Verify the old shot before the new axes can change return eligibility.
        if !waited
            && !self.manual
            && !self.undecidable
            && self.cover.is_none()
            && self.cameras[self.pick].works()
            && self.open().iter().any(|(_, at)| *at == Some(self.pick))
        {
            if let Err(reason) = self.check_encoded(self.pick) {
                self.wrong = Err(reason);
                return;
            }
        }
        let repeat = self
            .returning_behind_cover()
            .filter(|_| self.output == change && !self.cameras[self.pick].works());
        // One that finds no camera is refused.
        let result = self.engine.change_config(delta).await;
        let applied = |own: &ChangeConfigResult| own.phase == ConfigChangePhase::Applied;
        let undone = !result.as_ref().is_ok_and(applied);
        if !undone {
            self.accepted_size(change);
        }
        if undone && waited && !self.has_passthrough() {
            self.wrong = Err("an undone change ended the wait for passthrough".into());
        }
        self.join();
        if let Some(cover) = repeat {
            assert!(!undone, "repeated cover edit: {result:?}");
            self.wrong = self.check_encoded(cover);
            let inner = self.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert!(session.cameras.pick().unwrap().is_lost());
            for at in self.cameras_that(Camera::works) {
                self.check_source(session, at);
            }
        } else if !undone
            && !self.undecidable
            && self.output != self.cameras[self.pick].listed_size()
        {
            if let Some(cover) = self.returning_behind_cover() {
                self.wrong = self.check_encoded(cover);
            } else if self.cameras[self.pick].works() && self.cover.is_none() {
                self.wrong = self.check_encoded(self.pick);
            }
        }
    }

    /// The stream passes its camera through, or waits for that.
    fn has_passthrough(&self) -> bool {
        let inner = self.engine.inner.lock();
        let waits = inner.suspended_pick().is_some();
        let session = inner.session.as_ref();
        waits || session.is_some_and(|own| own.passthrough_camera.is_some())
    }

    /// The operator stops the stream and starts it with a listed camera. Discovery can still have to
    /// see what happened before the Stop.
    async fn restart(&mut self, random: &mut Random) {
        if self.cameras_that(Camera::works).is_empty() {
            return;
        }
        if random.chance(30) {
            self.log.push("late".into());
        } else {
            self.list();
        }
        self.log.push("restart".into());
        let open = self.open().into_iter().filter_map(|(_, own)| own);
        let open = open.collect();
        let stopped = self.engine.stop(None).await;
        stopped.expect("the stream stops");
        self.close(random, open);
        self.wrong = self.has_no_double();
        for _ in 0..random.below(5) {
            if self.wrong.is_ok() {
                self.wrong = self.happens_in_between(random);
            }
        }
        if random.chance(20) {
            self.log.push("forgotten".into());
            *self.engine.inner.lock().closed.lock() = Closed::default();
            self.list();
        }
        let is_there = |world: &Self, at: &usize| world.listed_as(*at).is_some();
        let mut works = self.cameras_that(Camera::works);
        if !works.iter().any(|at| is_there(self, at)) {
            self.list();
        }
        works.retain(|at| is_there(self, at));
        if works.is_empty() {
            self.wrong = Err("no camera that works is listed".into());
        }
        if self.wrong.is_err() {
            return;
        }
        let pick = random.one_of(&works);
        let id = self.listed_as(pick).unwrap();
        let mut known = self.cameras_that(|camera| camera.plugged);
        known.retain(|at| is_there(self, at));
        let (params, mode) = request(random, &id);
        let passthrough = params.video_passthrough;
        let name = self.cameras[pick].name;
        self.log.push(format!("start {name} as {id} {mode}"));
        match self.starts(random, pick, params).await {
            Ok(listed) => known.extend(listed),
            Err(refused) => {
                self.wrong = Err(format!("the Start is refused: {refused}"));
                return;
            }
        }
        for (at, camera) in self.cameras.iter_mut().enumerate() {
            camera.listed = known.contains(&at);
            if camera.listed {
                camera.seen = camera.port;
            }
            (camera.joined, camera.left, camera.came_from) = (false, false, None);
            camera.mistaken = false;
        }
        (self.pick, self.undecidable, self.taken_over) = (pick, false, false);
        self.owner = Some(self.engine.inner.lock().current_stream().unwrap().0);
        self.passthrough = passthrough;
        self.output = START_SIZE;
        self.manual = false;
        self.route = ReturnRoute::Strict;
        self.reopened = None;
        self.cover = None;
        self.now = self.now.max(Instant::now());
        self.join();
        self.join_by_the_record();
        let active = super::number_taken::on_air(&self.engine).1;
        if active != self.cameras[pick].port {
            self.wrong = Err(format!("{active} is on air after the Start, not {name}"));
        }
    }

    /// One that was unplugged just before a Start can have a place too, which waits for it.
    fn join_by_the_record(&mut self) {
        let inner = self.engine.inner.lock();
        let record = &inner.session.as_ref().unwrap().cameras;
        for camera in &mut self.cameras {
            let is_it = |own: &DiscoveredDevice| own.usb_attachment == camera.row.usb_attachment;
            camera.joined |= record.places().filter_map(Place::camera).any(is_it);
        }
    }

    /// What can happen between a Stop and the next Start. Discovery does not know it yet, unless it
    /// lists the cameras just then: all of them, or those that it has back so far.
    fn happens_in_between(&mut self, random: &mut Random) -> Result<(), String> {
        let previewed = self.previewed();
        let mut plugged = self.cameras_that(|camera| camera.plugged);
        plugged.retain(|at| Some(*at) != previewed);
        let away = self.cameras_that(|camera| !camera.plugged);
        match random.below(100) {
            0..=19 => {
                self.log.push("all listed".into());
                self.list();
                return self.is_listed_once();
            }
            20..=44 => {
                self.rows();
                let mut listed = self.with_a_node();
                listed.retain(|at| self.is_listed_now(random, *at));
                let rows = listed.iter().map(|at| self.cameras[*at].row.clone());
                let rows: Vec<_> = rows.collect();
                let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
                self.log.push(format!("listed {ids:?}"));
                discovery_lists(&self.engine, rows);
                self.has_row = listed;
            }
            45..=59 if !plugged.is_empty() => {
                let at = random.one_of(&plugged);
                self.unplug(at);
                self.log.push(format!("-{}", self.cameras[at].name));
                if self.cameras_that(Camera::works).is_empty() || random.chance(60) {
                    self.comes_back(random, at);
                }
            }
            60..=69 if !away.is_empty() => {
                let at = random.one_of(&away);
                self.comes_back(random, at);
            }
            70..=99 => {
                let mut works = self.cameras_that(Camera::works);
                works.retain(|at| Some(*at) != previewed && self.listed_as(*at).is_some());
                if works.is_empty() || previewed.is_some() && random.chance(50) {
                    self.log.push("no preview".into());
                    self.engine.preview_leg.deactivate();
                } else {
                    let at = random.one_of(&works);
                    let id = self.listed_as(at).unwrap();
                    self.log.push(format!("preview {}", self.cameras[at].name));
                    let answer = self.engine.preview_leg.activate(Some(&id));
                    if self.previewed() != Some(at) {
                        let shown = self.previewed().map(|own| self.cameras[own].name);
                        return Err(format!("the preview of {id} has {shown:?}: {answer:?}"));
                    }
                }
                self.close(random, previewed.into_iter().collect());
            }
            _ => {}
        }
        self.has_no_double()
    }

    /// Whether discovery has the row of a camera by now.
    fn is_listed_now(&self, random: &mut Random, at: usize) -> bool {
        random.chance(50) || self.has_row.contains(&at)
    }

    /// It is plugged in, mostly at the port it had at first.
    fn comes_back(&mut self, random: &mut Random, at: usize) {
        let mut free = PORTS.to_vec();
        free.retain(|port| {
            let mut plugged = self.cameras.iter().filter(|camera| camera.plugged);
            plugged.all(|own| own.port != *port)
        });
        let home = self.cameras[at].home;
        let port = if random.chance(60) && free.contains(&home) {
            home
        } else {
            random.one_of(&free)
        };
        let number = 2 + random.below(6);
        self.plug_in(at, port, number);
        let (name, number) = (self.cameras[at].name, self.cameras[at].number);
        self.log.push(format!("+{name}@{port}#{number}"));
    }

    /// The engine has closed these cameras. The kernel gives each a number again, mostly the lowest
    /// free one.
    fn close(&mut self, random: &mut Random, mut closed: Vec<usize>) {
        if random.chance(50) {
            closed.reverse();
        }
        while let Some(at) = closed.pop() {
            let mut others = self.with_a_node();
            others.retain(|own| *own != at && !closed.contains(own));
            let used: Vec<_> = others.iter().map(|own| self.cameras[*own].number).collect();
            let free: Vec<_> = (2..).filter(|own| !used.contains(own)).take(6).collect();
            let number = if random.chance(50) {
                free[0]
            } else {
                random.one_of(&free)
            };
            self.cameras[at].number = number;
            self.has_row.retain(|own| *own != at);
            let name = self.cameras[at].name;
            self.log.push(format!("{name}#{number}"));
        }
        self.rows();
    }

    /// Discovery has the closed cameras back while the Start waits for one, all of them or only some.
    /// The answer is which ones it has listed then.
    async fn starts(
        &mut self,
        random: &mut Random,
        pick: usize,
        params: StartParams,
    ) -> Result<Vec<usize>, EngineError> {
        let (send, waits) = tokio::sync::oneshot::channel();
        *self.engine.listing_wait.lock() = Some(send);
        let mut previewed = self.previewed();
        let mut listed = Vec::new();
        let engine = Arc::clone(&self.engine);
        let start = engine.start(params.clone());
        tokio::pin!(start);
        tokio::select! {
            started = &mut start => started,
            Ok(_) = waits => {
                // The Start has ended the preview.
                self.close(random, previewed.take().into_iter().collect());
                listed = self.with_a_node();
                if random.chance(50) {
                    listed.retain(|at| *at == pick || self.is_listed_now(random, *at));
                }
                self.has_row.clone_from(&listed);
                let rows = listed.iter().map(|at| self.cameras[*at].row.clone());
                discovery_lists(&self.engine, rows.collect());
                start.await
            }
        }?;
        *self.engine.listing_wait.lock() = None;
        self.engine.force_known_good(params);
        // Nobody watches the stream, so the preview is not back after it.
        self.engine.preview_leg.deactivate();
        let mut closed: Vec<_> = previewed.into_iter().collect();
        closed.retain(|at| self.open().iter().all(|(_, own)| *own != Some(*at)));
        self.close(random, closed);
        Ok(listed)
    }

    /// An open camera drops out, and the engine fails to open it. Then it resets itself: it is back at
    /// its port as another USB unit. The operator may restart the stream right after that.
    async fn resets_itself(&mut self, random: &mut Random) {
        let open = self.open().into_iter().filter_map(|(_, own)| own);
        let open: Vec<_> = open.filter(|at| self.cameras[*at].works()).collect();
        if open.is_empty() {
            return;
        }
        let at = random.one_of(&open);
        self.leaves_the_bus(at);
        self.cameras[at].hangs = true;
        self.notice().await;
        for _ in 0..=random.below(2) {
            if let Err(reason) = self.pass(1).await {
                self.wrong = Err(reason);
                return;
            }
        }
        let (port, number) = (self.cameras[at].port, 2 + random.below(6));
        self.unplug(at);
        self.plug_in(at, port, number);
        let name = self.cameras[at].name;
        self.log.push(format!("{name} resets itself #{number}"));
        for _ in 0..random.below(3) {
            if let Err(reason) = self.pass(1).await {
                self.wrong = Err(reason);
                return;
            }
        }
        if random.chance(60) {
            self.restart(random).await;
        }
    }

    async fn happens(&mut self, random: &mut Random) {
        if self.restarts {
            match random.below(100) {
                0..=14 => return self.restart(random).await,
                15..=24 => return self.resets_itself(random).await,
                _ => {}
            }
        }
        let plugged = self.cameras_that(|camera| camera.plugged);
        let away = self.cameras_that(|camera| !camera.plugged);
        let number = |random: &mut Random| 2 + random.below(6);
        match random.below(100) {
            0..=24 if !plugged.is_empty() => {
                let at = random.one_of(&plugged);
                self.unplug(at);
                self.log.push(format!("-{}", self.cameras[at].name));
                if random.chance(80) {
                    self.notice().await;
                } else {
                    self.log.push("unnoticed".into());
                }
            }
            25..=54 if !away.is_empty() => {
                let at = random.one_of(&away);
                self.comes_back(random, at);
            }
            55..=64 => {
                let on_the_hub = self.cameras_that(|camera| camera.plugged && camera.is_twin());
                self.log.push("hub".into());
                on_the_hub.iter().for_each(|at| self.unplug(*at));
                if random.chance(80) {
                    self.notice().await;
                }
                let mut back = on_the_hub;
                if random.chance(50) {
                    back.reverse();
                }
                if random.chance(50) {
                    back.pop();
                }
                for at in back {
                    let (port, number) = (self.cameras[at].port, number(random));
                    self.plug_in(at, port, number);
                    self.log
                        .push(format!("+{}#{number}", self.cameras[at].name));
                }
            }
            65..=68 => {
                let works = self.cameras_that(Camera::works);
                if works.is_empty() {
                    return;
                }
                let at = random.one_of(&works);
                self.leaves_the_bus(at);
                self.cameras[at].hangs = true;
                self.cameras[at].no_node = self.address.is_multiple_of(2);
                let how = if self.cameras[at].no_node {
                    "hangs and has no node"
                } else {
                    "hangs"
                };
                self.log.push(format!("{} {how}", self.cameras[at].name));
                self.notice().await;
            }
            69..=72 => {
                let open = self.open();
                let works = |own: &Option<usize>| own.is_some_and(|at| self.cameras[at].works());
                let open: Vec<_> = open.iter().filter(|(_, own)| works(own)).collect();
                if open.is_empty() {
                    return;
                }
                let (id, own) = random.one_of(&open);
                let pick = serde_json::json!({"input_id": id, "mode": "manual"});
                let picked = self
                    .engine
                    .switch_input(serde_json::from_value(pick).unwrap());
                if picked.await.is_ok() {
                    self.pick = own.unwrap();
                    self.manual = true;
                    self.route = ReturnRoute::Converted;
                    self.reopened = None;
                    self.cover = None;
                    self.log
                        .push(format!("pick {}", self.cameras[self.pick].name));
                }
            }
            73..=82 => {
                self.log.push("time".into());
                self.wrong = self.settle().await;
            }
            83..=89 => self.change(random, "1920x1080").await,
            // The twins cannot capture 720p directly, but encoded output can scale to it.
            90..=93 if self.cameras.iter().all(Camera::is_twin) => {
                self.change(random, "1280x720").await;
            }
            90..=99 => self.change(random, "852x480").await,
            _ => {}
        }
    }

    /// The stream's record has one place for each camera, and has those open that the graph has.
    fn has_one_place_each(&self) -> Result<(), String> {
        self.wrong.clone()?;
        let open = self.open();
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().ok_or("the stream has ended")?;
        let record = &session.cameras;
        let lost = &record.lost();
        let cameras = record.places().filter_map(Place::last_seen);
        let mut cameras: Vec<_> = cameras
            .map(|own| (&own.physical_group_id, &own.serial))
            .collect();
        cameras.sort();
        let twice = cameras.windows(2).any(|two| two[0] == two[1]);
        if twice || open.len() + lost.len() > self.cameras.len() {
            return Err(format!(
                "a camera has two places: open {open:?}, waits for {lost:?}, record {cameras:?}"
            ));
        }
        let unit = |own: DiscoveredDevice| (own.id, own.usb_attachment);
        let mut held: Vec<_> = session.held_devices().into_iter().map(unit).collect();
        let recorded = record.places().filter(|place| place.is_open());
        let recorded = recorded.map(|place| place.camera().cloned().unwrap());
        let mut recorded: Vec<_> = recorded.map(unit).collect();
        held.sort_by(|left, right| left.0.cmp(&right.0));
        recorded.sort_by(|left, right| left.0.cmp(&right.0));
        if held != recorded {
            return Err(format!(
                "the graph has {held:?} open, the record {recorded:?}"
            ));
        }
        Ok(())
    }

    /// `list-devices` has no camera and no ID twice, whatever discovery has by now.
    fn has_no_double(&self) -> Result<(), String> {
        let rows = self.engine.present_devices();
        let ids: BTreeSet<_> = rows.iter().map(|row| &row.id).collect();
        let ports: BTreeSet<_> = rows.iter().map(|row| &row.physical_group_id).collect();
        if ids.len() < rows.len() || ports.len() < rows.len() {
            let rows = rows.iter().map(|row| (&row.id, &row.physical_group_id));
            return Err(format!("listed twice: {:?}", rows.collect::<Vec<_>>()));
        }
        Ok(())
    }

    /// `list-devices` has every camera that is plugged in once, each under an ID of its own. One
    /// without a node can be missing.
    fn is_listed_once(&self) -> Result<(), String> {
        let rows = self.engine.present_devices();
        let without = self.cameras.iter().filter(|camera| camera.no_node);
        let without: Vec<_> = without.map(|own| &own.row.physical_group_id).collect();
        let mut ports: Vec<_> = rows
            .iter()
            .map(|row| row.physical_group_id.clone())
            .filter(|port| !without.contains(&port))
            .collect();
        let there = self.cameras.iter().filter(|camera| camera.has_node());
        let mut there: Vec<_> = there
            .map(|camera| camera.row.physical_group_id.clone())
            .collect();
        let mut ids: Vec<_> = rows.iter().map(|row| &row.id).collect();
        ports.sort();
        there.sort();
        ids.sort();
        ids.dedup();
        if ports != there || ids.len() != rows.len() {
            return Err(format!("the list has {ids:?} at {ports:?}, not {there:?}"));
        }
        Ok(())
    }

    /// Check the actual source before scaling, not the advertised ladder or the output.
    fn check_source<'a>(&self, session: &'a Session, at: usize) -> &'a str {
        let camera = &self.cameras[at];
        let leg = session
            .legs
            .iter()
            .find(|leg| {
                leg.is_capture
                    && leg.held_device.as_ref().is_some_and(|held| {
                        held.usb_attachment == camera.row.usb_attachment
                            && held.physical_group_id == camera.row.physical_group_id
                            && held.id == leg.id
                    })
            })
            .unwrap_or_else(|| panic!("{} not open at {}", camera.name, camera.port));
        let caps = leg.elements[0]
            .static_pad("src")
            .unwrap()
            .current_caps()
            .unwrap();
        assert!(caps.is_fixed(), "{caps}");
        let row = caps.structure(0).unwrap();
        assert_eq!(row.name().as_str(), "video/x-h264");
        let width = row.get::<i32>("width").unwrap();
        let height = row.get::<i32>("height").unwrap();
        let expected = if at == self.pick && self.strict_replay() {
            self.output
        } else {
            camera.listed_size()
        };
        assert_eq!(format!("{width}x{height}"), expected);
        assert_eq!(
            row.get::<gst::Fraction>("framerate").unwrap(),
            gst::Fraction::new(30, 1)
        );
        assert_eq!(session.switch_target_pad(&leg.id), Some(&leg.sink_pad));
        &leg.id
    }

    fn check_encoded(&self, air: usize) -> Result<(), String> {
        self.check_encoded_at(air, self.output)
    }

    fn check_encoded_at(&self, air: usize, program: &str) -> Result<(), String> {
        let inner = self.engine.inner.lock();
        assert_eq!(
            inner.current_stream().unwrap().0,
            *self.owner.as_ref().unwrap()
        );
        let session = inner.session.as_ref().unwrap();
        let intended = inner.intent.intended.as_ref().unwrap();
        let pick = session.cameras.pick().unwrap();
        assert_eq!(intended.input_id.as_deref(), Some(pick.id()));
        assert_eq!(intended.resolution.as_deref(), Some(self.output));
        assert_eq!(intended.framerate, Some(30.0));
        assert_eq!(intended.video_passthrough, self.passthrough);
        let status = session.active_encode();
        assert_eq!(status.passthrough, Some(false));
        let id = self.check_source(session, air);
        if status.active_input.as_deref() != Some(id) {
            let camera = &self.cameras[air];
            return Err(format!(
                "expected {} at {} ({id}) on air at {}, got {:?}",
                camera.name, camera.port, program, status.active_input
            ));
        }
        if air == self.pick {
            assert_eq!(pick.id(), id);
        }
        let switch = session.switch.as_ref().unwrap();
        assert_eq!(
            switch.property::<Option<gst::Pad>>("active-pad"),
            session.leg_pad(id).cloned()
        );
        drop(inner);
        super::super::recorded_camera::check_program(&self.engine, program, 30);
        Ok(())
    }

    /// Once the stream has settled.
    fn is_right(&mut self) -> Result<(), String> {
        self.list();
        self.has_one_place_each()?;
        self.is_listed_once()?;
        let open = self.open();
        let is_open = |at: usize| open.iter().any(|(_, own)| *own == Some(at));
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let (lost, active) = (&session.cameras.lost(), &session.active);
        let state = format!("on air {active}, open {open:?}, waits for {lost:?}");
        let works = self.cameras_that(Camera::works);
        if session.passthrough_camera.is_none() {
            if lost.len() > self.cameras.len() - works.len() {
                return Err(format!("a camera that is there is listed as lost: {state}"));
            }
            let missing = |at: &&usize| self.cameras[**at].joined && !is_open(**at);
            if let Some(at) = works.iter().find(missing).filter(|_| !self.taken_over) {
                return Err(format!(
                    "{} is there but not open: {state}",
                    self.cameras[*at].name
                ));
            }
        }
        let on_air = open
            .iter()
            .find(|(id, _)| id == active)
            .and_then(|(_, own)| *own);
        // Whatever happened, one that works is used.
        if on_air.is_none() && !works.is_empty() {
            return Err(format!("the picture is black: {state}"));
        }
        if !self.undecidable && works.contains(&self.pick) {
            let cover = self.returning_behind_cover();
            if self.strict_replay() && cover.is_some() {
                return Err(format!("strict return did not complete dwell: {state}"));
            }
            let expected = cover.unwrap_or(self.pick);
            if on_air != Some(expected) {
                return Err(format!(
                    "expected {} on air: {state}",
                    self.cameras[expected].name
                ));
            }
            assert_eq!(session.active_encode().active_input.as_ref(), Some(active));
            if let Some(switch) = &session.switch {
                let pad = session.switch_target_pad(active).expect("live target");
                assert_eq!(switch.property::<gst::Pad>("active-pad"), *pad);
            }
            if let Some(at) = cover {
                let id = self.check_source(session, self.pick);
                assert_eq!(session.cameras.pick().unwrap().id(), id);
                drop(inner);
                self.check_encoded(at)?;
            } else if self.strict_replay() && self.output != self.cameras[self.pick].listed_size() {
                drop(inner);
                self.check_encoded(self.pick)?;
            }
        }
        Ok(())
    }

    /// Only after the original walk: lose the cover, then let it reopen as a spare.
    async fn lose_cover(&mut self, at: usize) -> Result<(), String> {
        let id = self.listed_as(at).expect("serving camera listed");
        stops_sending(&self.engine, &id);
        self.cover = None;
        self.check_encoded(self.pick)?;
        assert_eq!(waiting(&self.engine).0, [id]);
        self.settle().await?;
        self.is_right()?;
        self.check_encoded(self.pick)?;
        let inner = self.engine.inner.lock();
        self.check_source(inner.session.as_ref().unwrap(), at);
        Ok(())
    }
}

/// A request for the camera `id`, and what it does with it.
fn request(random: &mut Random, id: &str) -> (StartParams, &'static str) {
    let passthrough = random.chance(50);
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough.then_some("on"));
    params.input_id = Some(id.into());
    params.resolution = Some(START_SIZE.into());
    params.framerate = Some(30.0);
    params.failover_rate_policy = random
        .chance(70)
        .then_some(cerastream_ipc::events::FailoverRatePolicy::Adapt);
    let mode = if passthrough {
        "passthrough"
    } else {
        "encoded"
    };
    (params, mode)
}

/// One sequence. The error tells what happened, and what is wrong after it.
async fn walk(number: u64, events: &mut Vec<String>) -> Result<(), String> {
    // The last one printed is the one that panicked.
    println!("sequence {number}");
    let mut random = Random::new(number);
    let fixture = Fixture::new();
    let mut world = Bench::start(&fixture, &mut random).await;
    world.restarts = number >= WITH_RESTARTS;
    if world.restarts {
        let preview = tokio::sync::broadcast::channel(16).0;
        world.engine.set_preview_publisher(preview);
    }
    let mut result = Ok(());
    for _ in 0..4 + random.below(7) {
        world.happens(&mut random).await;
        result = world.wrong.clone();
        if result.is_err() {
            break;
        }
        // Fewer than three seconds between two events, so a camera has not settled yet.
        for _ in 0..random.below(3) {
            world.notice().await;
            result = world.pass(1).await;
            if result.is_err() {
                break;
            }
        }
        result = result.and_then(|()| world.has_one_place_each());
        if result.is_err() {
            break;
        }
    }
    if result.is_ok() {
        result = world.settle().await.and_then(|()| world.is_right());
    }
    if result.is_ok() {
        // Every camera is back, each at its own port if that is free.
        world.log.push("| all back".into());
        for at in world.cameras_that(|camera| camera.hangs) {
            world.unplug(at);
        }
        for at in world.cameras_that(|camera| !camera.plugged) {
            let used = |port: &str| {
                world
                    .cameras
                    .iter()
                    .any(|own| own.plugged && own.port == port)
            };
            let home = world.cameras[at].home;
            let port = PORTS
                .into_iter()
                .chain([home])
                .rev()
                .find(|port| !used(port));
            let number = 2 + random.below(6);
            world.plug_in(at, port.unwrap(), number);
            result = world.pass(1).await;
            if result.is_err() {
                break;
            }
        }
        if result.is_ok() {
            result = world.settle().await.and_then(|()| world.is_right());
        }
    }
    if result.is_ok() {
        // Its own numbers, so a sequence stays the one it was.
        let mut random = Random::new(!number);
        result = world.is_lost_in_an_undone_change(&mut random).await;
    }
    if let Some(at) = world.returning_behind_cover().filter(|_| result.is_ok()) {
        result = world.lose_cover(at).await;
    }
    let stopped = world.engine.stop(None).await;
    if result.is_ok() {
        stopped.expect("the stream stops");
    }
    if world.undecidable {
        events.push("undecidable".into());
    }
    events.extend_from_slice(&world.log);
    result.map_err(|wrong| format!("{number}: {}\n    {wrong}", world.log.join(" ")))
}

/// A graph that starts on D has no pad switch to remember. Only an explicit
/// choice of D may turn the next output edit into direct passthrough.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_resize_keeps_an_unpicked_cover_encoded() {
    use super::lost_together::{assert_route, check_apply};
    use crate::engine::SessionMode::{Passthrough, Transcode};
    use ConfigChangePhase::{Applied, Reverted};

    if !in_own_process(
        module_path!(),
        "repeated_resize_keeps_an_unpicked_cover_encoded",
    ) {
        return;
    }
    const D: &str = "/dev/video4";
    for manual in [false, true] {
        let fixture = Fixture::new();
        let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
        params.input_id = Some(A.into());
        params.resolution = Some(START_SIZE.into());
        params.framerate = Some(30.0);
        let mut world = Bench::prepare(&fixture, true, false)
            .launch(params, "passthrough")
            .await;
        let engine = Arc::clone(&world.engine);
        let small = || serde_json::json!({"resolution":"852x480"});
        let direct_a = || {
            assert_route(&engine, Passthrough, (A, "5-1"));
            let inner = engine.inner.lock();
            let intended = inner.intent.intended.as_ref().unwrap();
            assert_eq!(intended.input_id.as_deref(), Some(A));
            assert_eq!(intended.video_passthrough, Some(VideoPassthrough::On));
            assert_eq!(intended.resolution.as_deref(), Some(START_SIZE));
        };
        direct_a();
        world.list();
        check_apply(&engine, small(), Reverted).await;
        direct_a();
        world.pass(1).await.unwrap();
        world.unplug(0);
        world.notice().await;
        assert_eq!(engine.inner.lock().suspended_pick().unwrap().id(), A);
        assert_route(&engine, Transcode, (C, "7-1"));
        {
            let inner = engine.inner.lock();
            assert_eq!(
                world.check_source(inner.session.as_ref().unwrap(), 2),
                "/dev/video6"
            );
        }

        world.unplug(2);
        world.notice().await;
        world.pass(1).await.unwrap();
        world.pass(1).await.unwrap();
        world.plug_in(2, "8-1", 4);
        world.pass(1).await.unwrap();
        {
            let inner = engine.inner.lock();
            assert_eq!(inner.suspended_pick().unwrap().id(), A);
            assert_eq!(world.check_source(inner.session.as_ref().unwrap(), 2), D);
        }
        if manual {
            let pick = serde_json::json!({"input_id": D, "mode":"manual"});
            engine
                .switch_input(serde_json::from_value(pick).unwrap())
                .await
                .unwrap();
            world.list();
            check_apply(&engine, small(), Applied).await;
            assert_route(&engine, Passthrough, (D, "8-1"));
            world.unplug(2);
            world.notice().await;
            assert_eq!(engine.inner.lock().suspended_pick().unwrap().id(), D);
        } else {
            for _ in 0..2 {
                world.list();
                check_apply(&engine, small(), Applied).await;
                world.accepted_size("852x480");
                world.check_encoded(2).unwrap();
                assert_route(&engine, Transcode, (D, "8-1"));
                assert_eq!(waiting(&engine).0, [A]);
                {
                    let inner = engine.inner.lock();
                    let intended = inner.intent.intended.as_ref().unwrap();
                    assert_eq!(intended.input_id.as_deref(), Some(A));
                    assert_eq!(intended.video_passthrough, Some(VideoPassthrough::On));
                    assert!(inner.suspended_pick().is_none());
                    let session = inner.session.as_ref().unwrap();
                    assert_eq!(session.cameras.pick().unwrap().id(), A);
                    assert_eq!(world.check_source(session, 1), C);
                }
                world.pass(1).await.unwrap();
                world.pass(1).await.unwrap();
            }
            world.unplug(2);
            stops_sending(&engine, D);
            world.check_encoded(1).unwrap();
            assert!(engine.inner.lock().intent.pending.is_none());
        }
        assert_route(&engine, Transcode, (C, "7-1"));
        engine.stop(None).await.unwrap();
    }
}

/// Seed 5639: a change while C covers proves the encoded graph. Undo the next
/// change after A opens again but before the stable-return tick can resume it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_during_rejoin_preserves_passthrough() {
    if !in_own_process(module_path!(), "undo_during_rejoin_preserves_passthrough") {
        return;
    }
    let fixture = Fixture::new();
    let mut world = Bench::start(&fixture, &mut Random::new(5639)).await;
    world.unplug(0);
    world.notice().await;
    world.list();
    let engine = Arc::clone(&world.engine);
    let resize =
        |size: &str| serde_json::from_value(serde_json::json!({"resolution": size})).unwrap();
    let applied = engine.change_config(resize("1920x1080")).await.unwrap();
    assert_eq!(applied.phase, ConfigChangePhase::Applied);
    assert_eq!(super::number_taken::on_air(&engine).1, "7-1");

    world.plug_in(0, "4-1", 5);
    world.pass(1).await.unwrap();
    assert!(world.open().iter().any(|(_, camera)| *camera == Some(0)));
    assert_eq!(super::number_taken::on_air(&engine).1, "7-1");
    world.list();
    let undone = engine.change_config(resize("1280x720")).await.unwrap();
    assert_eq!(undone.phase, ConfigChangePhase::Reverted);

    world.now = world.now.max(Instant::now());
    world.pass(5).await.unwrap();
    let port = super::number_taken::on_air(&engine).1;
    let status = {
        let inner = engine.inner.lock();
        inner.session.as_ref().unwrap().active_encode()
    };
    engine.stop(None).await.unwrap();
    assert_eq!(port, "4-1");
    assert_eq!(status.passthrough, Some(true));
}

async fn walks(part: u64) {
    let asked = std::env::var("CERASTREAM_CAMERA_WALKS").ok();
    let count = asked.map_or(WALKS, |count| count.parse().expect("a number"));
    let (mut wrong, mut events) = (Vec::new(), Vec::new());
    for at in 0..count {
        for first in [0, WITH_RESTARTS] {
            let result = walk(first + at * PARTS + part, &mut events).await;
            wrong.extend(result.err().inspect(|wrong| println!("{wrong}")));
        }
    }
    let how_many = |event: &str| events.iter().filter(|own| *own == event).count();
    println!(
        "{} sequences: {} events, {} restarts, {} rebuilds, {} the ports cannot decide",
        2 * count,
        events.len(),
        events
            .iter()
            .filter(|own| own.starts_with("restart"))
            .count(),
        how_many("rebuilt"),
        how_many("undecidable")
    );
    assert!(
        wrong.is_empty(),
        "{} of {} sequences go wrong:\n{}",
        wrong.len(),
        2 * count,
        wrong.join("\n")
    );
}

macro_rules! walks {
    ($($name:ident: $part:expr,)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $name() {
            if in_own_process(module_path!(), stringify!($name)) {
                walks($part).await;
            }
        }
    )*};
}

walks! {
    each_camera_keeps_one_place_1: 0,
    each_camera_keeps_one_place_2: 1,
    each_camera_keeps_one_place_3: 2,
    each_camera_keeps_one_place_4: 3,
    each_camera_keeps_one_place_5: 4,
    each_camera_keeps_one_place_6: 5,
    each_camera_keeps_one_place_7: 6,
    each_camera_keeps_one_place_8: 7,
}
