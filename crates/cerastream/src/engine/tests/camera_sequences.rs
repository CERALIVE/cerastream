//! Long sequences of what happens to the cameras of a live stream, with settings changes in between, and the
//! failures found that way as short tests. The walks in `camera_walk.rs` ask which camera is which. These ask
//! what the viewers get. Each camera refuses what it does not list, and a layout is really built.
//!
//! Whatever came before, this has to hold ([`Stage::is_right`]):
//!
//! 1. The stream ends only when the operator stops it.
//! 2. A camera that works is on air, and what leaves the engine is what that one sends now. The picture is
//!    never black and never an old one while a camera works, also not for a moment. `camera_pictures.rs` reads
//!    every single one that goes out, from the event on that changes what viewers should see.
//! 3. Each visible camera sends a native mode. The encoder scales and retimes to the requested output.
//! 4. A format that no camera can send is undone. It is not reported as applied, and all settings are as before.
//!    With no camera at all, a change is refused.
//! 5. A change leaves the camera on air where it is, unless it names another one.
//!
//! A sequence depends on its number alone. `CERASTREAM_CAMERA_SEQUENCES` runs that many of them for each set
//! of cameras, instead of [`SEQUENCES`].

use super::camera_pictures::{self, Look};
use super::*;
use crate::engine::composition::{READY_TRIAL_SPEC, SOFTWARE_COMPOSITOR};
use crate::engine::composition_suspend::composition_suspend_tick_at;
use crate::engine::tests::camera_identity::camera_walk::Random;
use crate::engine::tests::live_apply_camera_return::run_pending;
use crate::engine::STANDBY_LEG_ID;
use cerastream_core::graph::spec::ElementSpec;
use serde_json::Value;

/// The sequences each test runs.
const SEQUENCES: u64 = 2;

#[path = "layout_cover.rs"]
mod layout_cover;
#[path = "receiver/live_tail.rs"]
mod live_tail;
#[path = "receiver/inset_wait.rs"]
mod receiver_inset;
#[path = "receiver/layout.rs"]
mod receiver_layout;
/// What happens in one sequence, before every camera is back.
const STEPS: usize = 24;
/// The tests that run sequences. Each has numbers of its own.
const PARTS: u64 = 8;

const HD: (u32, u32) = (1280, 720);
const SD: (u32, u32) = (852, 480);

/// The camera a stream starts with. In a layout it is the main one.
const MAIN: usize = 0;
/// A backup with one size and rate. In a layout it is the inset.
const SECOND: usize = 1;
/// A backup with the modes of the main camera, which is in no layout.
const THIRD: usize = 2;
static CAMERAS: [(&str, &str); 3] = [
    ("front", "serial-A"),
    ("rear", "serial-B"),
    ("third", "serial-C"),
];

struct Camera {
    name: &'static str,
    serial: &'static str,
    /// Its name, or that with another number.
    id: String,
    plugged: bool,
    /// The stream has opened it: it was there at the Start, at a change after that, or as nothing else was left.
    joined: bool,
    /// The stream had it open when it last came to rest, so nothing has to wait for it.
    works: bool,
}

#[derive(Clone, PartialEq)]
struct Set {
    size: (u32, u32),
    rate: u32,
    chosen: usize,
    manual: bool,
    /// A returning pick can be open without taking this camera off air.
    cover: Option<usize>,
    layout: bool,
    encoder: &'static str,
}

impl Set {
    const fn new(layout: bool) -> Self {
        Self {
            size: HD,
            rate: 30,
            chosen: MAIN,
            manual: false,
            cover: None,
            layout,
            encoder: "v4l_mjpeg",
        }
    }

    /// The cameras viewers are to see, the main one first.
    fn cameras(&self) -> Vec<usize> {
        // The one of the two that is not the main camera is in the box.
        let inset = if self.chosen == MAIN { SECOND } else { MAIN };
        let mut cameras = vec![self.chosen];
        cameras.extend(self.layout.then_some(inset));
        cameras
    }
}

fn encoder() -> Value {
    json!({"pipeline":"auto"})
}

/// No camera here sends that format, and nothing can be rescaled to it.
fn impossible() -> Value {
    json!({"input_mode":"uvc_h264"})
}

fn impossible_alone() -> Value {
    json!({"composition":null,"input_mode":"uvc_h264"})
}

fn layout() -> Value {
    json!({"composition":{"secondary_input_id":"rear","layout":"pip-top-right"}})
}

/// The modes of the cameras in this process. The main and the third one have both sizes at 30 fps.
fn set_up(second: (u32, u32), rate: u32) {
    OWN.set(&[HD, SD]).unwrap();
    REAR.set(second).unwrap();
    REAR_RATE.set(rate).unwrap();
    record_sizes(&[HD, SD, second]);
    SOFTWARE_COMPOSITOR.store(true, Ordering::SeqCst);
    let sizes = [
        (MAIN, HD),
        (MAIN, SD),
        (SECOND, second),
        (THIRD, HD),
        (THIRD, SD),
    ];
    camera_pictures::watch(&sizes);
}

fn sizes(at: usize) -> &'static [(u32, u32)] {
    let own = REAR.get().filter(|_| at == SECOND);
    own.map_or_else(|| *OWN.get().unwrap(), std::slice::from_ref)
}

/// Whether the camera can send what is set as it is.
fn can(at: usize, set: &Set) -> bool {
    let odd = ODD.get().filter(|_| at != SECOND);
    odd == Some(&(set.size.0, set.size.1, set.rate))
        || (sizes(at).contains(&set.size)
            && (set.rate == rate_of(CAMERAS[at].0)
                || at == SECOND
                    && REAR_RANGE
                        .get()
                        .is_some_and(|&(min, max)| (min..=max).contains(&set.rate))))
}

/// A stream, and the cameras as they are, whatever the engine makes of it.
struct Stage {
    engine: Arc<Engine>,
    trace: String,
    positions: usize,
    extra_edits: usize,
    cameras: Vec<Camera>,
    set: Set,
    /// The stream follows a backup in its size and rate.
    adapts: bool,
    /// The stream has a layout, or can have one.
    layouts: bool,
    /// How far the engine's clock is ahead.
    ahead: Duration,
    /// Nothing happened since the stream was last right for some time.
    settled: bool,
    _fixture: Fixture,
}

impl Stage {
    async fn start(cameras: usize, layouts: bool, adapts: bool) -> Self {
        Self::start_with(cameras, Set::new(layouts), adapts).await
    }

    async fn start_with(cameras: usize, set: Set, adapts: bool) -> Self {
        Self::routed(cameras, set, adapts, None).await
    }
    async fn routed(cameras: usize, set: Set, adapts: bool, port: Option<u16>) -> Self {
        Self::prepared(cameras, set, adapts, port, |fixture, engine| {
            if port.is_none() {
                fixture.set_transport(engine, Arc::new(StubTransport));
            }
        })
        .await
    }

    async fn prepared(
        cameras: usize,
        set: Set,
        adapts: bool,
        port: Option<u16>,
        prepare: impl FnOnce(&Fixture, &mut Engine),
    ) -> Self {
        GONE.lock().clear();
        AT_OPEN.lock().clear();
        let fixture = Fixture::new();
        let mut engine = fixture.routed_engine(AudioBackend::Alsa);
        prepare(&fixture, &mut engine);
        let engine = Arc::new(engine);
        let trial = ElementSpec::new("compositor");
        READY_TRIAL_SPEC
            .lock()
            .push((Arc::as_ptr(&engine) as usize, trial));
        let cameras = CAMERAS[..cameras].iter().map(|&(name, serial)| Camera {
            name,
            serial,
            id: name.into(),
            plugged: true,
            joined: true,
            works: true,
        });
        let mut stage = Self {
            engine,
            trace: String::new(),
            positions: 0,
            extra_edits: 0,
            cameras: cameras.collect(),
            layouts: set.layout,
            set,
            adapts,
            ahead: Duration::ZERO,
            settled: false,
            _fixture: fixture,
        };
        stage.list();
        stage.launch_to(port).await;
        stage
    }

    async fn launch(&mut self) {
        self.launch_to(None).await;
    }
    async fn launch_to(&mut self, port: Option<u16>) {
        let mut choice = json!({
            "pipeline": self.set.encoder,
            "input_id": self.cameras[self.set.chosen].id,
            "framerate": self.set.rate,
            "failover_rate_policy": if self.adapts { "adapt" } else { "retime" },
        });
        if let Some(port) = port {
            choice["srt"] = json!({"host":"127.0.0.1","port":port,"latency_ms":200});
            choice["audio"] = json!({"mode":"default","codec":"aac"});
        }
        if self.set.layout {
            choice["composition"] = layout()["composition"].clone();
        }
        println!(
            "  {} start {}x{} {choice}",
            self.trace, self.set.size.0, self.set.size.1
        );
        for camera in &mut self.cameras {
            camera.joined = camera.plugged;
            camera.works = camera.plugged;
        }
        camera_pictures::forget();
        self.expects();
        let (width, height) = self.set.size;
        start_at(&self.engine, &format!("{width}x{height}"), choice).await;
        self.settled = false;
        self.rests().await;
    }

    async fn stop(&self) -> Result<(), String> {
        let stopped = self.engine.stop(None).await;
        stopped.map_err(|error| format!("the stream does not stop: {error}"))?;
        let inner = self.engine.inner.lock();
        if inner.session.is_some() || inner.state != StreamState::Idle {
            return Err(format!("the stream is {:?} after the Stop", inner.state));
        }
        camera_pictures::none_was_wrong()
    }

    fn rows(&self) -> Vec<DiscoveredDevice> {
        let row = |(at, own): (usize, &Camera)| {
            let camera = || device(&own.id, own.serial, sizes(at));
            own.plugged.then(camera)
        };
        self.cameras.iter().enumerate().filter_map(row).collect()
    }

    fn list(&self) {
        *self.engine.device_registry_guard() = registry_with_devices(self.rows());
    }

    /// The camera is unplugged, and discovery knows, but the engine has not looked yet.
    fn pull(&mut self, at: usize) {
        println!("  {} -{}", self.trace, self.cameras[at].id);
        self.cameras[at].plugged = false;
        if self.set.cover == Some(at) {
            self.set.cover = None;
        }
        self.settled = false;
        self.expects();
        GONE.lock().push(self.cameras[at].id.clone());
        self.list();
    }

    fn unplug(&mut self, at: usize) {
        self.pull(at);
        self.engine.capture_rebind_tick();
    }

    /// The camera is back, `renumbered` or as it was. The second one keeps its number: the simulated camera
    /// knows its one mode by that.
    fn plug_in(&mut self, at: usize, renumbered: bool) {
        if at == self.set.chosen && !self.set.layout && !self.set.manual && !can(at, &self.set) {
            // Decide before rebind, from the fixture, never from the resulting active pad.
            // At 7.08 third was open before rear joined. Equal HD30 spares break
            // ties in open order. At 14.13 layout-off already kept rear instead.
            self.set.cover = match self.plugged().as_slice() {
                [] => None,
                [only] => Some(*only),
                [SECOND, THIRD] => self.set.cover.or(Some(THIRD)),
                others => panic!("unexpected cover roster {others:?}"),
            };
            assert_eq!(self.camera_on_air(), self.set.cover, "before replug");
        }
        let camera = &mut self.cameras[at];
        if renumbered && camera.id == camera.name {
            camera.id = format!("{}-2", camera.name);
        } else if renumbered {
            camera.id = camera.name.into();
        }
        // Nothing is left under its old number.
        GONE.lock().retain(|id| *id != camera.id);
        camera.plugged = true;
        camera.works = false;
        println!("  {} +{}", self.trace, camera.id);
        self.settled = false;
        self.expects();
        self.list();
        self.engine.settled_rebind_tick();
        if let Some(cover) = self.set.cover {
            assert_eq!(self.camera_on_air(), Some(cover), "after replug");
        }
    }

    /// The camera is unplugged as the engine opens it for that `time` from now on.
    fn unplug_as_it_opens(&self, at: usize, time: usize) {
        let id = self.cameras[at].id.clone();
        println!("  {} -{id} as it opens, time {time}", self.trace);
        let (gone, rows) = (id.clone(), self.rows());
        let engine = Arc::downgrade(&self.engine);
        let without = self.allowed(&self.set, Some(at));
        let unplug = move || {
            camera_pictures::expect(without);
            let left = {
                let mut all_gone = GONE.lock();
                all_gone.push(gone);
                let there = |row: &DiscoveredDevice| !all_gone.contains(&row.id);
                rows.into_iter().filter(there).collect()
            };
            // Discovery hears of it on a thread of its own, as from udev.
            let (heard, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if let Some(engine) = engine.upgrade() {
                    *engine.device_registry_guard() = registry_with_devices(left);
                }
                heard.send(()).expect("the camera is being opened");
            });
            done.recv_timeout(Duration::from_secs(5))
                .expect("discovery hears of it");
        };
        AT_OPEN.lock().push((id, time, Box::new(unplug)));
    }

    /// The engine did open the camera of [`Self::unplug_as_it_opens`] that often, so it is gone.
    fn dropped(&mut self, at: usize) -> bool {
        self.settled = false;
        let reached = AT_OPEN
            .lock()
            .iter()
            .all(|(id, ..)| *id != self.cameras[at].id);
        self.cameras[at].plugged &= !reached;
        if reached && self.set.cover == Some(at) {
            self.set.cover = None;
        }
        reached
    }

    /// No change runs any more, and a camera on air has proven the settings.
    async fn rests(&self) {
        let engine = &self.engine;
        let rests = || {
            engine.known_good_tick();
            let inner = engine.inner.lock();
            if inner.change_in_flight || inner.transition_scheduled {
                return false;
            }
            let shows_a_camera = inner.session.as_ref().is_some_and(|own| {
                let mut legs = own.legs.iter();
                legs.any(|leg| leg.is_capture && leg.id == own.active)
            });
            let unproven = shows_a_camera && engine.known_good.lock().has_candidate();
            !unproven
        };
        let over = async {
            while !rests() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), over)
            .await
            .expect("the stream comes to rest");
    }

    /// Time passes, with everything the engine does by itself.
    async fn half_a_minute(&mut self) {
        self.ahead += Duration::from_secs(30);
        let now = Instant::now() + self.ahead;
        {
            let mut inner = self.engine.inner.lock();
            let ctx = inner.session.as_mut().and_then(|own| own.rebind.as_mut());
            if let Some(ctx) = ctx {
                ctx.test_clock = Some(Arc::new(move || now));
            }
        }
        self.engine.capture_rebind_tick();
        self.engine.settled_rebind_tick();
        // Longer than the engine waits for a camera that has just come back, or for one that is lost.
        let later = now + Duration::from_secs(60);
        self.engine.rate_adapt_tick_at(later);
        self.engine.passthrough_suspend_tick_at(later);
        composition_suspend_tick_at(&mut self.engine.inner.lock(), later);
        for _ in 0..3 {
            if self.engine.inner.lock().intent.pending.is_none() {
                break;
            }
            run_pending(&self.engine).await;
            self.rests().await;
        }
    }

    /// The stream has to become right within four minutes, and stay it. It may only take that time if a camera
    /// is back that was away. A wrong picture on the way there is not forgiven.
    async fn settle(&mut self) -> Result<(), String> {
        println!("  time");
        let mut in_a_row = 0;
        for _ in 0..8 {
            self.half_a_minute().await;
            let waits = in_a_row == 0 && self.can_get_better();
            self.goes_on()?;
            let look = self.viewers_see().await?;
            if waits && !self.is_best(look) {
                self.settings_are_right(true)?;
                if let Some(visible) = look {
                    self.check_modes(visible)?;
                }
                continue;
            }
            self.check(look)?;
            in_a_row += 1;
            if in_a_row == 2 {
                if let Some(on_air) = self.camera_on_air() {
                    self.cameras[on_air].joined = true;
                }
                for camera in &mut self.cameras {
                    camera.works = camera.plugged && camera.joined;
                }
                self.settled = true;
                self.expects();
                return Ok(());
            }
        }
        Err("the stream does not settle".into())
    }

    async fn settle_first(&mut self) -> Result<(), String> {
        if self.settled {
            return Ok(());
        }
        self.settle().await
    }

    /// The operator changes a setting. The phase that ended in, or none if it was refused at once.
    async fn change(&mut self, delta: &Value) -> Option<ConfigChangePhase> {
        let stream = self.engine.inner.lock().current_stream().unwrap();
        let asked = serde_json::from_value(delta.clone()).unwrap();
        let answer = self.engine.change_config(asked).await;
        let phase = answer.map(|own| own.phase);
        println!("  {} {delta}: {phase:?}", self.trace);
        self.rests().await;
        assert_eq!(self.engine.inner.lock().current_stream(), Some(stream));
        if phase.is_ok() {
            // It is built again, with every camera that is there.
            for camera in &mut self.cameras {
                camera.joined |= camera.plugged;
            }
        }
        phase.ok()
    }

    /// A change that a camera can do is applied, and everything is right at once.
    async fn applies(&mut self, delta: Value, next: Set) -> Result<(), String> {
        let before = self.on_air();
        let (old_size, old_rate) = self.checked_output();
        camera_pictures::expect(self.allowed(&next, None));
        let phase = self.change(&delta).await;
        if phase != Some(ConfigChangePhase::Applied) {
            return Err(format!("{delta} is not applied: {phase:?}"));
        }
        let names_a_camera = next.chosen != self.set.chosen;
        self.set = next;
        self.is_right().await?;
        if delta.get("resolution").is_some() || delta.get("framerate").is_some() {
            let size = delta["resolution"].as_str().unwrap_or(&old_size);
            let rate = delta["framerate"].as_f64().unwrap_or(old_rate);
            assert_eq!(self.output(), Some((size.to_owned(), rate)), "{delta}");
        }
        self.kept(before.filter(|_| !names_a_camera))
    }

    /// A change that cannot be done is tried, and undone. That leaves everything as it was.
    async fn is_undone(&mut self, delta: Value) -> Result<(), String> {
        self.changes_nothing(delta, Some(ConfigChangePhase::Reverted))
            .await
    }

    /// Without any camera, a change is not even tried.
    async fn is_refused(&mut self, delta: Value) -> Result<(), String> {
        self.changes_nothing(delta, None).await
    }

    async fn changes_nothing(
        &mut self,
        delta: Value,
        ends: Option<ConfigChangePhase>,
    ) -> Result<(), String> {
        let before = self.on_air();
        let (size, rate) = self.checked_output();
        let phase = self.change(&delta).await;
        if phase != ends {
            return Err(format!("{delta} ends as {phase:?}, not {ends:?}"));
        }
        self.is_right().await?;
        check_program(&self.engine, &size, rate as i32);
        self.kept(before)
    }

    /// The camera that was on air `before` still is.
    fn kept(&self, before: Option<String>) -> Result<(), String> {
        let now = self.on_air();
        match before {
            Some(before) if now.as_ref() != Some(&before) => {
                Err(format!("a change put {now:?} on air instead of {before}"))
            }
            _ => Ok(()),
        }
    }

    fn on_air(&self) -> Option<String> {
        let inner = self.engine.inner.lock();
        inner.session.as_ref().map(|own| own.active.clone())
    }

    fn camera_on_air(&self) -> Option<usize> {
        let active = self.on_air()?;
        self.cameras.iter().position(|own| own.id == active)
    }

    fn plugged(&self) -> Vec<usize> {
        let all = 0..self.cameras.len();
        all.filter(|at| self.cameras[*at].plugged).collect()
    }

    /// An ineligible return cannot displace a working cover. Losing that cover
    /// puts the open pick first again, including during an Apply or undo.
    fn best(set: &Set, there: &[usize]) -> Vec<(u8, Look)> {
        if let Some(cover) = set.cover.filter(|at| there.contains(at)) {
            return vec![(1, Look::one(cover))];
        }
        let mut own = set.cameras();
        own.retain(|at| there.contains(at));
        match (own.first(), own.get(1)) {
            (Some(&main), Some(&inset)) => {
                let (main, inset) = (Some(main), Some(inset));
                vec![(3, Look { main, inset })]
            }
            (Some(&one), None) => vec![(if set.layout { 2 } else { 3 }, Look::one(one))],
            _ if there.is_empty() => vec![(0, Look::BLACK)],
            _ => there.iter().map(|at| (1, Look::one(*at))).collect(),
        }
    }

    /// What viewers may see if `set` is what the operator has, and the camera `gone` is unplugged. A camera that
    /// has just come back can still need time. Until then, only what the others give is right.
    fn allowed(&self, set: &Set, gone: Option<usize>) -> Vec<(u8, Look)> {
        let mut there = self.plugged();
        there.retain(|at| Some(*at) != gone);
        let (works, back): (Vec<_>, Vec<_>) =
            there.into_iter().partition(|at| self.cameras[*at].works);
        let mut allowed = Vec::new();
        for some in 0..1 << back.len() {
            let mut there = works.clone();
            let ready = back
                .iter()
                .enumerate()
                .filter(|(bit, _)| some >> bit & 1 == 1);
            there.extend(ready.map(|(_, at)| *at));
            allowed.extend(Self::best(set, &there));
        }
        allowed
    }

    /// A camera that needs time can give viewers more than those that work now.
    fn can_get_better(&self) -> bool {
        let there = self.plugged();
        let works = there.iter().copied().filter(|at| self.cameras[*at].works);
        let rank = |cameras: &[usize]| Self::best(&self.set, cameras)[0].0;
        rank(&works.collect::<Vec<_>>()) < rank(&there)
    }

    fn expects(&self) {
        camera_pictures::expect(self.allowed(&self.set, None));
    }

    /// What the engine says is on air. A layout without its main camera sends nothing for two seconds.
    fn look(&self) -> Result<Option<Look>, String> {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().ok_or("the stream has ended")?;
        if session.active == STANDBY_LEG_ID {
            return Ok(Some(Look::BLACK));
        }
        let at = |id: &str| self.cameras.iter().position(|own| own.id == id);
        let main = at(&session.active);
        let main = Some(main.ok_or_else(|| format!("{} is on air", session.active))?);
        let layout = session.composition.as_ref();
        if layout.is_some_and(crate::engine::composition::CompositionSession::is_down) {
            return Ok(None);
        }
        let mut open = session.legs.iter().filter(|leg| leg.is_capture);
        let second = layout.map(|own| own.secondary_input_id.clone());
        let second = second.filter(|id| open.any(|leg| leg.id == *id));
        let inset = second.and_then(|id| at(&id));
        Ok(Some(Look { main, inset }))
    }

    /// Viewers really see what the engine says is on air, and no picture was wrong until now.
    async fn viewers_see(&self) -> Result<Option<Look>, String> {
        camera_pictures::none_was_wrong()?;
        let look = self.look()?;
        if let Some(look) = look {
            camera_pictures::arrives(look).await?;
        }
        Ok(look)
    }

    fn settings_are_right(&self, waits: bool) -> Result<(), String> {
        let Set { size, rate, .. } = self.set;
        let chosen = &self.cameras[self.set.chosen];
        let cameras = self.set.cameras();
        let inset = cameras.get(1).map(|at| &self.cameras[*at].id);
        let expected = json!({
            "input_id": chosen.id,
            "resolution": format!("{}x{}", size.0, size.1),
            "framerate": f64::from(rate),
            "pipeline": self.set.encoder,
            "second": inset,
            "input_mode": null,
        });
        let inner = self.engine.inner.lock();
        let own = inner.intent.intended.as_ref().ok_or("nothing is set")?;
        let layout = own.composition.as_ref();
        // It can have another number, and the stream has not opened it yet.
        let is_old = |id: &&String| {
            waits && !chosen.works && (*id == chosen.name || **id == format!("{}-2", chosen.name))
        };
        let id = own.input_id.as_ref();
        let id = id.filter(is_old).map_or(id, |_| Some(&chosen.id));
        let actual = json!({
            "input_id": id,
            "resolution": own.resolution,
            "framerate": own.framerate,
            "pipeline": own.pipeline,
            "second": layout.map(|layout| &layout.secondary_input_id),
            "input_mode": own.input_mode,
        });
        if actual != expected {
            return Err(format!("the settings are {actual}, not {expected}"));
        }
        Ok(())
    }

    /// The stream goes on, and no camera is on air that is gone.
    fn goes_on(&self) -> Result<(), String> {
        let active = self.on_air().ok_or("the stream has ended")?;
        let state = self.engine.inner.lock().state;
        if state != StreamState::Streaming {
            return Err(format!("the stream is {state:?}"));
        }
        let gone = self.cameras.iter().filter(|own| !own.plugged);
        if gone.map(|own| &own.id).any(|id| *id == active) {
            return Err(format!("{active} is on air, but gone"));
        }
        Ok(())
    }

    /// Everything that the head of this file asks for.
    async fn is_right(&self) -> Result<(), String> {
        self.goes_on()?;
        self.check(self.viewers_see().await?)
    }

    fn is_best(&self, look: Option<Look>) -> bool {
        Self::best(&self.set, &self.plugged())
            .iter()
            .any(|(_, own)| Some(*own) == look)
    }

    fn check(&self, look: Option<Look>) -> Result<(), String> {
        self.settings_are_right(false)?;
        if !self.is_best(look) {
            let best = Self::best(&self.set, &self.plugged());
            let best: Vec<_> = best.iter().map(|(_, own)| own.to_string()).collect();
            let look = look.map_or_else(|| "nothing".into(), |own| own.to_string());
            return Err(format!("{look} is on air, not {}", best.join(" or ")));
        }
        let both = self
            .set
            .cameras()
            .iter()
            .all(|at| self.cameras[*at].plugged);
        self.has_the_layout(self.set.layout && both)?;
        self.check_modes(look.ok_or("no picture")?)
    }

    fn check_modes(&self, look: Look) -> Result<(), String> {
        let Set { size, rate, .. } = self.set;
        let adapted = self.adapts && look.main != Some(self.set.chosen) && is_adapted(&self.engine);
        // Only rear can lower a walk's program. A larger or faster backup
        // cannot raise it, even while another leg carries the adapted graph.
        let ((width, height), fps) = if adapted {
            (size.min(sizes(SECOND)[0]), rate.min(rate_of("rear")))
        } else {
            (size, rate)
        };
        check_program(
            &self.engine,
            &format!("{width}x{height}"),
            fps.try_into().unwrap(),
        );
        self.check_inputs(look)
    }

    fn check_inputs(&self, look: Look) -> Result<(), String> {
        let Set { size, rate, .. } = self.set;
        let reopened = self.set.cover.and_then(|cover| {
            assert_eq!(look.main, Some(cover), "working cover");
            self.cameras[self.set.chosen]
                .plugged
                .then_some(self.set.chosen)
        });
        for at in look.main.into_iter().chain(look.inset).chain(reopened) {
            let id = &self.cameras[at].id;
            let (media, w, h, fraction) =
                matrix::pad(&self.engine, id).ok_or_else(|| format!("missing pad for {id}"))?;
            let sent = Set {
                size: (w.try_into().unwrap(), h.try_into().unwrap()),
                rate: fraction.numer().try_into().unwrap(),
                ..self.set.clone()
            };
            if media != "image/jpeg"
                || fraction.denom() != 1
                || !can(at, &sent)
                || can(at, &self.set) && (sent.size != size || sent.rate != rate)
            {
                return Err(format!(
                    "{id} sends {media} {w}x{h} at {fraction}, set {size:?} at {rate}"
                ));
            }
        }
        Ok(())
    }

    // Bind the snapshot to the actual encoder pad before a graph can be replaced.
    fn checked_output(&self) -> (String, f64) {
        let (size, rate) = self.output().unwrap();
        check_program(&self.engine, &size, rate as i32);
        (size, rate)
    }

    /// The size and the rate of the stream, whatever its camera sends.
    fn output(&self) -> Option<(String, f64)> {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref()?;
        Some((session.encode_resolution.clone(), session.encode_framerate))
    }

    /// The layout is on air if `both` of its cameras are there. Without one it can be on air with the other.
    fn has_the_layout(&self, both: bool) -> Result<(), String> {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().ok_or("the stream has ended")?;
        let live = session.composition.as_ref();
        let works = live.is_some_and(|own| !own.is_down());
        if both && !works {
            return Err("both cameras of the layout are there, but it is not on air".into());
        }
        if live.is_some() && !self.set.layout {
            return Err("a layout is on air that is not set".into());
        }
        Ok(())
    }

    async fn decisions(
        &mut self,
        number: u64,
        steps: impl Iterator<Item = usize>,
    ) -> Result<(), String> {
        self.settle().await?;
        for step in steps {
            // Keep each decision reproducible independently of earlier random draws.
            let random = &mut Random::new(number * 1_000 + step as u64);
            self.trace = format!("{number}.{step:02}");
            match random.below(100) {
                0..=49 => self.a_cable_moves(random).await?,
                50..=74 => self.a_setting_changes(random, (number, step)).await?,
                75..=84 => {
                    self.another_picture_is_chosen(random, (number, step))
                        .await?
                }
                85..=94 => self.a_camera_drops_in_a_change(random).await?,
                _ => self.starts_again(random).await?,
            }
            self.positions += 1;
        }
        self.trace.clear();
        Ok(())
    }

    async fn runs(&mut self, number: u64) -> Result<(), String> {
        self.decisions(number, 0..STEPS).await?;
        println!("  all back");
        for at in 0..self.cameras.len() {
            if !self.cameras[at].plugged {
                self.plug_in(at, false);
            }
        }
        self.settle().await
    }

    async fn a_cable_moves(&mut self, random: &mut Random) -> Result<(), String> {
        let (size, rate) = self.checked_output();
        // The third camera of a stream with layouts stays, as a stand-in for the other two.
        let last = if self.layouts { SECOND } else { THIRD };
        let (there, away): (Vec<_>, Vec<_>) = (0..=last).partition(|at| self.cameras[*at].plugged);
        if away.is_empty() || (!there.is_empty() && random.chance(45)) {
            self.unplug(random.one_of(&there));
        } else {
            let one = random.one_of(&away);
            self.plug_in(one, one != SECOND && random.chance(40));
        }
        // The next thing can happen before the stream has settled. A layout gives its main camera two seconds
        // to come back, and sends nothing for that long.
        if !self.set.layout && random.chance(30) {
            self.goes_on()?;
            let visible = self.viewers_see().await?.ok_or("no picture")?;
            check_program(&self.engine, &size, rate as i32);
            return self.check_inputs(visible);
        }
        self.settle().await
    }

    /// Whether the main and the second camera of a layout are away.
    fn lacks(&self) -> (bool, bool) {
        let away = |at: usize| self.set.layout && !self.cameras[at].plugged;
        (away(MAIN), away(SECOND))
    }

    async fn a_setting_changes(
        &mut self,
        random: &mut Random,
        slot: (u64, usize),
    ) -> Result<(), String> {
        self.settle_first().await?;
        if self.camera_on_air().is_none() {
            return self.is_refused(encoder()).await;
        }
        let (no_main, no_second) = self.lacks();
        let no_second = no_second && !no_main;
        match random.below(3) {
            0 => {
                let next = Set {
                    encoder: "auto",
                    ..self.set.clone()
                };
                self.applies(encoder(), next).await
            }
            1 if no_second => self.is_undone(impossible_alone()).await,
            1 => self.is_undone(impossible()).await,
            _ => {
                let mut options = Vec::new();
                for size in [HD, SD] {
                    let delta = json!({"resolution":format!("{}x{}", size.0, size.1)});
                    let next = self.set.clone();
                    options.push((delta, Set { size, ..next }));
                }
                for rate in [25, 30] {
                    let next = self.set.clone();
                    options.push((json!({"framerate":rate}), Set { rate, ..next }));
                }
                options.retain(|(_, next)| *next != self.set);
                let (delta, mut next) = options.swap_remove(random.below(options.len()));
                if can(next.chosen, &next) {
                    next.cover = None;
                }
                // Earlier edits used to be omitted. Keep the new toggle and also exercise
                // the original request from a different value on the same live cover.
                let original = match slot {
                    (5, 16) | (14, 16) => json!({"framerate":25}),
                    (14, 6) => json!({"resolution":"852x480"}),
                    _ => return self.applies(delta, next).await,
                };
                let before = self.set.clone();
                let label = self.trace.clone();
                self.trace = format!("{label} control");
                self.applies(delta.clone(), next.clone()).await?;
                self.extra_edits += 1;
                self.trace.clone_from(&label);
                self.applies(original, before).await?;
                self.trace = format!("{label} restore");
                self.applies(delta, next).await?;
                self.extra_edits += 1;
                Ok(())
            }
        }
    }

    /// The operator picks another camera, or turns a layout on or off.
    async fn another_picture_is_chosen(
        &mut self,
        random: &mut Random,
        slot: (u64, usize),
    ) -> Result<(), String> {
        self.settle_first().await?;
        let there = self.plugged();
        let mut next = self.set.clone();
        if self.layouts {
            next.layout = !self.set.layout;
            // Turning off the layout keeps its surviving inset, not the spare.
            next.cover = (!next.layout
                && !there.contains(&next.chosen)
                && there.contains(&SECOND)
                && !can(next.chosen, &next))
            .then_some(SECOND);
            let mut cameras = next.cameras().into_iter();
            return if next.layout && cameras.all(|at| there.contains(&at)) {
                self.applies(layout(), next).await
            } else if !next.layout && !there.is_empty() {
                self.applies(json!({"composition":null}), next).await
            } else {
                self.a_cable_moves(random).await
            };
        }
        // The original draws indexed a native-only list. Keep the actual operator
        // actions, not those indices into a different list after an output edit.
        let (target, named) = match slot {
            (0, 23) | (1, 3) | (8, 0) | (9, 0) => ("third", true),
            (8, 1) => ("rear", true),
            (2, 20) | (8, 14) => ("front-2", true),
            (11, 20) => ("third-2", true),
            (0, 7) => ("rear", false),
            (1, 13) | (3, 1) | (8, 3) | (9, 3) => ("front", false),
            (2, 22) => ("front-2", false),
            (3, 0) | (9, 6) | (11, 1) => ("third", false),
            (2, 21) | (8, 8) | (8, 21) => ("third-2", false),
            // Rear alone was not an alternative to third here. Front comes back.
            (9, 9) => return self.a_cable_moves(random).await,
            _ => {
                let adapted = self.adapts && !there.contains(&self.set.chosen);
                let mut others = there;
                others.retain(|at| *at != self.set.chosen);
                if others.is_empty() || adapted {
                    return self.a_cable_moves(random).await;
                }
                let camera = &self.cameras[random.one_of(&others)];
                (camera.id.as_str(), !camera.joined || random.chance(50))
            }
        };
        next.chosen = self
            .cameras
            .iter()
            .position(|camera| camera.plugged && camera.id == target)
            .ok_or_else(|| format!("{}: missing {target}", self.trace))?;
        next.manual = true;
        next.cover = None;
        let id = self.cameras[next.chosen].id.clone();
        if named {
            return self.applies(json!({"input_id":id}), next).await;
        }
        assert!(self.cameras[next.chosen].joined, "switch to unopened {id}");
        println!("  {} switch to {id}", self.trace);
        camera_pictures::expect(self.allowed(&next, None));
        switch(&self.engine, &id).await;
        self.set = next;
        self.is_right().await
    }

    /// A camera is unplugged as a change, or the undo of one, opens it. It has to be opened that often.
    async fn a_camera_drops_in_a_change(&mut self, random: &mut Random) -> Result<(), String> {
        self.settle_first().await?;
        let can_be_done = random.chance(50);
        let mut delta = if can_be_done { encoder() } else { impossible() };
        if self.camera_on_air().is_none() {
            return self.is_refused(delta).await;
        }
        let mut cameras = self.plugged();
        if self.set.layout {
            cameras.retain(|at| *at != THIRD);
        }
        if cameras.is_empty() {
            return self.a_cable_moves(random).await;
        }
        let (at, time) = (random.one_of(&cameras), 1 + random.below(2));
        if !can_be_done && self.lacks().1 {
            delta = impossible_alone();
        }
        self.unplug_as_it_opens(at, time);
        let phase = self.change(&delta).await;
        let lost_cover = self.set.cover == Some(at);
        if !self.dropped(at) {
            let name = self.cameras[at].name;
            return Err(format!(
                "{delta} does not open {name} {time} times, so it is still there"
            ));
        }
        match phase {
            Some(ConfigChangePhase::Applied) if can_be_done => self.set.encoder = "auto",
            Some(ConfigChangePhase::Reverted) => {}
            _ => return Err(format!("{delta} ends as {phase:?} after the loss")),
        }
        if lost_cover {
            self.is_right().await?;
        }
        self.settle().await
    }

    /// The operator stops the stream, and starts it with a camera that can send what is set.
    async fn starts_again(&mut self, random: &mut Random) -> Result<(), String> {
        let mut next = Set::new(false);
        let mut able = self.plugged();
        able.retain(|at| can(*at, &next) && (!self.layouts || *at == MAIN));
        if able.is_empty() {
            return self.a_cable_moves(random).await;
        }
        self.stop().await?;
        next.chosen = random.one_of(&able);
        next.layout = self.layouts && self.cameras[SECOND].plugged && random.chance(80);
        self.set = next;
        self.launch().await;
        self.settle().await
    }
}

async fn sequence(number: u64, layouts: bool) -> Result<(usize, usize), String> {
    let mut random = Random::new(number);
    let cameras = if layouts { 2 + random.below(2) } else { 3 };
    let adapts = !layouts && random.chance(50);
    let mut stage = Stage::start(cameras, layouts, adapts).await;
    let result = stage.runs(number).await;
    result.and(stage.stop().await)?;
    Ok((stage.positions, stage.extra_edits))
}

async fn sequences(part: u64, second: (u32, u32), rate: u32, layouts: bool) {
    set_up(second, rate);
    let asked = std::env::var("CERASTREAM_CAMERA_SEQUENCES").ok();
    let count = asked.map_or(SEQUENCES, |count| count.parse().expect("a number"));
    let mut wrong = Vec::new();
    let (mut positions, mut extras) = (0, 0);
    for at in 0..count {
        let number = at * PARTS + part;
        println!("sequence {number}");
        match sequence(number, layouts).await {
            Ok((steps, edits)) => {
                assert_eq!(steps, 24, "sequence {number}");
                assert_eq!(
                    edits,
                    match number {
                        5 => 2,
                        14 => 4,
                        _ => 0,
                    },
                    "sequence {number}"
                );
                positions += steps;
                extras += edits;
            }
            Err(error) => {
                println!("  WRONG: {error}");
                wrong.push(format!("{number}: {error}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {count} sequences go wrong. Their steps are above.\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    if count == SEQUENCES {
        assert_eq!(positions, 48);
        assert_eq!(
            extras,
            match part {
                5 => 2,
                6 => 4,
                _ => 0,
            }
        );
    }
    println!("Camera sequences part {part}: {positions} positions, {extras} extra edits");
}

macro_rules! sequences {
    ($($name:ident: $($set:expr),*;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $name() {
            if isolated() {
                sequences($($set),*).await;
            }
        }
    )*};
}

sequences! {
    a_backup_of_the_same_size_keeps_the_stream_right: 0, HD, 30, false;
    a_smaller_backup_keeps_the_stream_right: 1, SD, 30, false;
    a_larger_backup_keeps_the_stream_right: 2, (1920, 1080), 30, false;
    a_layout_keeps_the_stream_right_1: 4, HD, 30, true;
    a_layout_keeps_the_stream_right_2: 5, HD, 30, true;
    a_layout_keeps_the_stream_right_3: 6, HD, 30, true;
    a_layout_keeps_the_stream_right_4: 7, HD, 30, true;
}

/// In sequence 10 the first format request drops the only camera back from standby.
/// Try the ordinary request first as well, while that camera can still answer it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_back_from_standby_undoes_an_impossible_format() {
    if !isolated() {
        return;
    }
    set_up((1920, 1080), 30);
    let mut stage = Stage::start(3, false, true).await;
    println!("standby control, not a walk");
    stage.decisions(10, (0..6).chain([7, 6])).await.unwrap();
    assert_eq!(stage.camera_on_air(), None);
    stage.is_refused(impossible()).await.unwrap();
    stage.stop().await.unwrap();
}

/// The other cameras have the rate of this one as well, so the operator can set it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slower_backup_keeps_the_stream_right() {
    if isolated() {
        ODD.set((HD.0, HD.1, 25)).unwrap();
        sequences(3, HD, 25, false).await;
    }
}

async fn edit_on_rear(delta: Value, after_return: bool) {
    let mut stage = Stage::start(2, false, false).await;
    stage.settle().await.unwrap();
    if after_return {
        stage.unplug(MAIN);
        stage.settle().await.unwrap();
        stage.plug_in(MAIN, false);
        stage.settle().await.unwrap();
    }
    stage.set.chosen = SECOND;
    stage.expects();
    switch(&stage.engine, "rear").await;
    stage.is_right().await.unwrap();
    let mut next = stage.set.clone();
    if let Some(rate) = delta["framerate"].as_u64() {
        next.rate = rate.try_into().unwrap();
    } else {
        assert_eq!(delta["resolution"], "852x480");
        next.size = SD;
    }
    stage.applies(delta, next).await.unwrap();
    stage.settle().await.unwrap();
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_only_the_original_camera_has_is_rescaled_on_the_switched_camera() {
    if isolated() {
        ODD.set((HD.0, HD.1, 25)).unwrap();
        set_up(HD, 30);
        edit_on_rear(json!({"framerate":25}), false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_change_does_not_leave_the_switched_camera_after_a_return() {
    if isolated() {
        set_up(SD, 30);
        edit_on_rear(json!({"framerate":25}), true).await;
    }
}

fn split_pair(rear_rate: u32) {
    OWN.set(&[HD]).unwrap();
    REAR.set((1920, 1080)).unwrap();
    REAR_RATE.set(rear_rate).unwrap();
    record_sizes(&[HD, (1920, 1080)]);
    camera_pictures::watch(&[(MAIN, HD), (SECOND, (1920, 1080))]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_change_that_neither_camera_sends_keeps_the_switched_camera() {
    if isolated() {
        split_pair(30);
        edit_on_rear(json!({"framerate":60}), false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_change_keeps_the_smaller_camera_switched_to() {
    if isolated() {
        ODD.set((HD.0, HD.1, 25)).unwrap();
        set_up(SD, 30);
        edit_on_rear(json!({"framerate":25}), false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_change_keeps_the_camera_switched_to() {
    if isolated() {
        set_up((640, 360), 30);
        edit_on_rear(json!({"resolution":"852x480"}), false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_and_rate_split_between_two_cameras_keep_the_chosen_one() {
    if !isolated() {
        return;
    }
    split_pair(25);
    let mut stage = Stage::start(2, false, false).await;
    stage.settle().await.unwrap();
    let next = Set {
        size: (1920, 1080),
        ..stage.set.clone()
    };
    stage
        .applies(json!({"resolution":"1920x1080"}), next)
        .await
        .unwrap();
    stage.settle().await.unwrap();
    stage.stop().await.unwrap();
}

// Rear offers the requested size, but only at 25. The program keeps front at 30.
async fn resize_on_front(mut stage: Stage, source: (u32, u32), size: (u32, u32)) {
    stage.settle().await.unwrap();
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    let rear = (
        "image/jpeg".to_owned(),
        i32::try_from(size.0).unwrap(),
        i32::try_from(size.1).unwrap(),
        gst::Fraction::new(25, 1),
    );
    assert_eq!(matrix::pad(&stage.engine, "rear").unwrap(), rear);
    let output = format!("{}x{}", size.0, size.1);
    let next = Set {
        size,
        ..stage.set.clone()
    };
    stage
        .applies(json!({"resolution":output}), next)
        .await
        .unwrap();
    check_jpeg(&stage.engine, "front", source, &output, 30).await;
    stage.settle().await.unwrap();
    check_jpeg(&stage.engine, "front", source, &output, 30).await;
    assert_eq!(matrix::pad(&stage.engine, "rear").unwrap(), rear);
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn front_keeps_720p_over_sd_when_only_rear_offers_1080p25() {
    if isolated() {
        set_up((1920, 1080), 25);
        resize_on_front(Stage::start(2, false, false).await, HD, (1920, 1080)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn front_keeps_1080p30_when_only_rear_offers_720p25() {
    if !isolated() {
        return;
    }
    let front = (1920, 1080);
    OWN.set(ONLY_1080P).unwrap();
    REAR.set(HD).unwrap();
    REAR_RATE.set(25).unwrap();
    record_sizes(&[front, HD]);
    camera_pictures::watch(&[(MAIN, front), (SECOND, HD)]);
    let initial = Set {
        size: front,
        ..Set::new(false)
    };
    resize_on_front(Stage::start_with(2, initial, false).await, front, HD).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_1440x1080_only_camera_stays_native_when_the_program_changes_to_4k() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, &[(1440, 1080)]);
    start_at(
        &engine,
        "1920x1080",
        json!({"failover_rate_policy":"retime"}),
    )
    .await;
    let stream = engine.inner.lock().current_stream().unwrap();
    check_jpeg(&engine, "front", (1440, 1080), "1920x1080", 30).await;
    let phase = change(&engine, json!({"resolution":"3840x2160"})).await;
    assert_eq!(phase, ConfigChangePhase::Applied);
    check_jpeg(&engine, "front", (1440, 1080), "3840x2160", 30).await;
    after_a_while(&engine);
    check_jpeg(&engine, "front", (1440, 1080), "3840x2160", 30).await;
    assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_or_a_rate_that_the_camera_on_air_lacks_is_rescaled() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for chosen in [MAIN, SECOND] {
        let mut stage = Stage::start(2, false, false).await;
        stage.settle().await.unwrap();
        if chosen == SECOND {
            let next = Set {
                chosen,
                ..stage.set.clone()
            };
            stage
                .applies(json!({"input_id":"rear"}), next)
                .await
                .unwrap();
        }
        for size in [SD, (1920, 1080), HD] {
            let next = Set {
                size,
                ..stage.set.clone()
            };
            let delta = json!({"resolution":format!("{}x{}", size.0, size.1)});
            stage.applies(delta, next).await.unwrap();
        }
        for rate in [25, 60] {
            let next = Set {
                rate,
                ..stage.set.clone()
            };
            stage
                .applies(json!({"framerate":rate}), next)
                .await
                .unwrap();
        }
        stage.settle().await.unwrap();
        stage.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_or_a_rate_that_a_camera_of_a_layout_lacks_is_rescaled() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for early_loss in [false, true] {
        let mut stage = layout_beside(2).await;
        if early_loss {
            stage.unplug(MAIN);
        }
        let next = Set {
            size: SD,
            ..stage.set.clone()
        };
        let resize = json!({"resolution":"852x480"});
        if early_loss {
            // The broken layout has not yet selected its cover.
            assert_eq!(
                stage.change(&resize).await,
                Some(ConfigChangePhase::Applied)
            );
            stage.set = next;
            stage.is_right().await.unwrap();
            assert_eq!(stage.camera_on_air(), Some(SECOND));
        } else {
            stage.applies(resize, next).await.unwrap();
        }
        let next = Set {
            rate: 25,
            ..stage.set.clone()
        };
        stage.applies(json!({"framerate":25}), next).await.unwrap();
        returns(stage).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_is_refused_as_soon_as_no_camera_is_left() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.unplug(SECOND);
    stage.unplug(MAIN);
    let generation = stage.engine.inner.lock().counter;
    assert_eq!(stage.change(&json!({"composition":null})).await, None);
    assert_eq!(stage.engine.inner.lock().counter, generation);
    stage.settings_are_right(false).unwrap();
    stage.settle().await.unwrap();
    // Suspension itself can replace the graph. Neither retry may do so.
    let (generation, graph, settings) = {
        let inner = stage.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (
            inner.counter,
            session.picture.graph.clone(),
            inner.intent.intended.clone(),
        )
    };
    for delta in [json!({"composition":null}), json!({"framerate":25})] {
        stage.is_refused(delta).await.unwrap();
        let inner = stage.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(inner.counter, generation);
        assert!(Arc::ptr_eq(&graph, &session.picture.graph));
        assert_eq!(inner.intent.intended, settings);
    }
    returns(stage).await;
}

fn lose_layout_during_apply(stage: &mut Stage) {
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    use gstreamer::prelude::Cast;

    let router = CaptureErrorRouter::live(Arc::clone(&stage.engine.inner));
    for at in [SECOND, MAIN] {
        let source = {
            let inner = stage.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let leg = session
                .legs
                .iter()
                .find(|leg| leg.id == stage.cameras[at].id)
                .unwrap();
            leg.elements[0].clone()
        };
        stage.pull(at);
        router.route(Some(source.upcast_ref()), "read failed");
    }
    let inner = stage.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert!(session.composition.as_ref().unwrap().is_down());
    assert!(!session.legs.iter().any(|leg| leg.is_capture));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_layout_before_applying_refuses_without_rebuilding() {
    if isolated() {
        empty_layout_during_change(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_layout_after_applying_reverts_without_rebuilding() {
    if isolated() {
        empty_layout_during_change(true).await;
    }
}

async fn empty_layout_during_change(applying: bool) {
    use cerastream_ipc::messages::ChangeReceipt;

    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    let engine = stage.engine.clone();
    let stream = engine.inner.lock().current_stream().unwrap().0;
    let graph = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .picture
        .graph
        .clone();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    let barrier = if applying {
        &engine.applying_barrier
    } else {
        &engine.rollback_proof_barrier
    };
    *barrier.lock() = Some((entered, held));
    let edit = serde_json::from_value(json!({
        "framerate":25,"attempt_id":"layout","stream_id":stream,"receipt":true
    }))
    .unwrap();
    let worker = engine.clone();
    let change = tokio::spawn(async move { worker.change_config(edit).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    lose_layout_during_apply(&mut stage);
    resume.send(()).unwrap();
    let result = change.await.unwrap();
    let receipt = engine
        .inner
        .lock()
        .stop_ledger
        .change
        .receipts
        .lookup(&stream, "layout");
    if applying {
        let reply = result.unwrap();
        assert_eq!(reply.state, StreamState::Streaming);
        assert_eq!(reply.phase, ConfigChangePhase::Reverted);
        assert_eq!(reply.reason.as_deref(), Some("no_camera"));
        assert_eq!(
            receipt,
            ChangeReceipt::Settled {
                phase: ConfigChangePhase::Reverted,
                reason: Some("no_camera".into()),
                locked_size: None,
            }
        );
    } else {
        assert!(
            matches!(result, Err(EngineError::ParamsInvalid(_))),
            "{result:?}"
        );
        assert_eq!(receipt, ChangeReceipt::NotFound);
    }
    {
        let inner = engine.inner.lock();
        assert!(Arc::ptr_eq(
            &graph,
            &inner.session.as_ref().unwrap().picture.graph
        ));
    }
    stage.settings_are_right(false).unwrap();
    stage.settle().await.unwrap();
    assert_eq!(stage.on_air().as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(engine.inner.lock().current_stream().unwrap().0, stream);
    returns(stage).await;
}

async fn undo_on_rear(stage: &mut Stage) {
    assert_eq!(stage.camera_on_air(), Some(SECOND));
    let before = matrix::pad(&stage.engine, "rear").unwrap();
    assert_eq!(before.0, "image/jpeg");
    let output = stage.output().unwrap();
    stage.is_undone(impossible()).await.unwrap();
    assert_eq!(matrix::pad(&stage.engine, "rear"), Some(before));
    assert_eq!(stage.output(), Some(output));
    assert_eq!(
        stage.engine.known_good_confirmed().unwrap().input_mode,
        None
    );
}

/// The chosen camera drops as a change opens it, and its backup covers for it. A format that no camera has is
/// undone after that, as it is if the camera was unplugged at any other time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_format_is_asked_for_after_the_chosen_camera_dropped_in_a_change() {
    if !isolated() {
        return;
    }
    set_up((1920, 1080), 30);
    for (adapts, delta) in [(true, encoder()), (true, impossible()), (false, encoder())] {
        let mut stage = Stage::start(2, false, adapts).await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.settle().await.unwrap();
        stage.unplug_as_it_opens(MAIN, 1);
        let phase = stage.change(&delta).await;
        if phase == Some(ConfigChangePhase::Applied) {
            assert_eq!(delta, encoder());
            stage.set.encoder = "auto";
        } else {
            assert_eq!(phase, Some(ConfigChangePhase::Reverted));
        }
        assert!(stage.dropped(MAIN), "the change opens the chosen camera");
        stage.settle().await.unwrap();
        assert_eq!(stage.camera_on_air(), Some(SECOND));
        undo_on_rear(&mut stage).await;
        stage.plug_in(MAIN, false);
        stage.settle().await.unwrap();
        assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
        stage.stop().await.unwrap();
    }
}

/// The main camera of a layout is away, and the layout is turned off. Its second camera covers for the main one.
/// A format that no camera has is undone after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_format_is_asked_for_after_a_layout_is_turned_off_without_its_main_camera() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.unplug(MAIN);
    stage.settle().await.unwrap();
    let next = Set {
        layout: false,
        ..stage.set.clone()
    };
    let off = json!({"composition":null});
    stage.applies(off, next).await.unwrap();
    undo_on_rear(&mut stage).await;
    // Neither the refused format nor the old layout may leak into another edit.
    let next = Set {
        encoder: "auto",
        ..stage.set.clone()
    };
    stage.applies(encoder(), next).await.unwrap();
    let jpeg = json!({"input_mode":"mjpeg"});
    assert_eq!(stage.change(&jpeg).await, Some(ConfigChangePhase::Applied));
    assert_eq!(matrix::pad(&stage.engine, "rear").unwrap().0, "image/jpeg");
    assert!(stage.viewers_see().await.unwrap() == Some(Look::one(SECOND)));
    stage
        .applies(json!({"input_mode":null}), stage.set.clone())
        .await
        .unwrap();
    returns(stage).await;
}

/// A layout of the main and the second camera is on air, with or without a third one beside it.
async fn layout_beside(cameras: usize) -> Stage {
    println!("a layout, {cameras} cameras");
    let mut stage = Stage::start(cameras, true, false).await;
    stage.settle().await.unwrap();
    stage
}

/// Both cameras of the layout are back, and it is on air again.
async fn returns(mut stage: Stage) {
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    for at in [MAIN, SECOND] {
        if !stage.cameras[at].plugged {
            stage.plug_in(at, false);
        }
    }
    stage.settle().await.unwrap();
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_only_layout_follows_the_verified_main_under_its_new_number() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    {
        let mut inner = stage.engine.inner.lock();
        inner.remember_trial();
        inner
            .intent
            .intended
            .as_mut()
            .unwrap()
            .composition
            .as_mut()
            .unwrap()
            .layout = serde_json::from_value(json!("pip-bottom-left")).unwrap();
    }
    stage.unplug(MAIN);
    stage.settle().await.unwrap();
    stage.plug_in(MAIN, true);
    assert!(matrix::pad(&stage.engine, "front-2").is_some());
    {
        let inner = stage.engine.inner.lock();
        let live = inner.recovery_params().unwrap();
        assert_eq!(live.input_id.as_deref(), Some("front-2"));
        assert_eq!(
            live.composition.as_ref().unwrap().secondary_input_id,
            "rear"
        );
        let accepted = inner
            .intent
            .intended
            .as_ref()
            .unwrap()
            .composition
            .as_ref()
            .unwrap();
        assert_eq!(
            serde_json::to_value(accepted.layout).unwrap(),
            json!("pip-bottom-left")
        );
        assert_eq!(
            serde_json::to_value(live.composition.as_ref().unwrap().layout).unwrap(),
            json!("pip-top-right")
        );
    }
    returns(stage).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_is_on_air_again_after_a_change_without_its_main_camera() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for (cameras, renumbered) in [(2, false), (2, true), (3, false)] {
        let mut stage = layout_beside(cameras).await;
        stage.unplug(MAIN);
        stage.settle().await.unwrap();
        let next = Set {
            encoder: "auto",
            ..stage.set.clone()
        };
        stage.applies(encoder(), next).await.unwrap();
        stage.plug_in(MAIN, renumbered);
        returns(stage).await;
    }
}

/// Both cameras have both sizes.
fn set_up_alike() {
    // Without a size of its own, the second camera has those of the others.
    OWN.set(&[HD, SD]).unwrap();
    record_sizes(&[HD, SD]);
    SOFTWARE_COMPOSITOR.store(true, Ordering::SeqCst);
    let sizes = [(MAIN, HD), (MAIN, SD), (SECOND, HD), (SECOND, SD)];
    camera_pictures::watch(&sizes);
}

/// The main camera of a layout is away. It comes back into the layout, also after a size that both cameras have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_returns_after_a_size_that_both_cameras_have() {
    if !isolated() {
        return;
    }
    set_up_alike();
    let mut stage = layout_beside(2).await;
    stage.unplug(MAIN);
    stage.settle().await.unwrap();
    let next = Set {
        size: SD,
        ..stage.set.clone()
    };
    let delta = json!({"resolution":"852x480"});
    stage.applies(delta, next).await.unwrap();
    assert_eq!(stage.output(), Some(("852x480".into(), 30.0)));
    returns(stage).await;
}

/// The main camera of a layout is away. A format that no camera has is undone, and the layout returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_returns_after_a_format_that_no_camera_has() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.unplug(MAIN);
    stage.settle().await.unwrap();
    stage.is_undone(impossible()).await.unwrap();
    returns(stage).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_role_swap_while_waiting_returns_rear_with_front_in_the_inset() {
    if !isolated() {
        return;
    }
    let full = (1920, 1080);
    OWN.set(&[(1920, 1080), HD]).unwrap();
    REAR.set(full).unwrap();
    record_sizes(&[full, HD]);
    SOFTWARE_COMPOSITOR.store(true, Ordering::SeqCst);
    camera_pictures::watch(&[(MAIN, full), (MAIN, HD), (SECOND, full)]);
    let initial = Set {
        size: full,
        ..Set::new(true)
    };
    let mut stage = Stage::start_with(2, initial, false).await;
    stage.settle().await.unwrap();
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    stage.unplug(MAIN);
    stage.settle().await.unwrap();
    // The new inset must be listed. Reopen front without advancing the return clock.
    stage.plug_in(MAIN, false);
    assert!(matrix::pad(&stage.engine, "front").is_some());
    assert!(stage.engine.inner.lock().covering_layout());
    stage.settings_are_right(false).unwrap();
    assert!(stage.viewers_see().await.unwrap() == Some(Look::one(SECOND)));
    stage.check_modes(Look::one(SECOND)).unwrap();
    camera_pictures::expect(vec![(1, Look::one(SECOND))]);
    let swap = json!({
        "input_id":"rear",
        "composition":{"secondary_input_id":"front","layout":"pip-top-right"}
    });
    assert_eq!(stage.change(&swap).await, Some(ConfigChangePhase::Applied));
    stage.set.chosen = SECOND;
    stage.settings_are_right(false).unwrap();
    assert!(stage.viewers_see().await.unwrap() == Some(Look::one(SECOND)));
    stage.check_modes(Look::one(SECOND)).unwrap();
    stage.expects();
    stage.settle().await.unwrap();
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

/// The main camera of a layout is away, and the operator picks the second one. A pick counts more than what the
/// layout waits for, so that camera is the main one from now on, and the other one is in the box once it is
/// back. The change that `delta` makes still works, before that and after.
async fn the_second_camera_is_picked(delta: Value, next: impl Fn(Set) -> Set) {
    for is_back in [false, true] {
        let mut stage = layout_beside(2).await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.unplug(MAIN);
        stage.settle().await.unwrap();
        let picked = Set {
            chosen: SECOND,
            ..stage.set.clone()
        };
        let pick = json!({"input_id":"rear"});
        stage.applies(pick, picked).await.unwrap();
        if is_back {
            stage.plug_in(MAIN, false);
            stage.settle().await.unwrap();
        }
        let next = next(stage.set.clone());
        stage.applies(delta.clone(), next).await.unwrap();
        assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
        returns(stage).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_second_camera_is_the_main_one_and_takes_another_encoder() {
    if isolated() {
        set_up(HD, 30);
        the_second_camera_is_picked(encoder(), |set| Set {
            encoder: "auto",
            ..set
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_second_camera_is_the_main_one_and_takes_another_size() {
    if isolated() {
        set_up_alike();
        let delta = json!({"resolution":"852x480"});
        the_second_camera_is_picked(delta, |set| Set { size: SD, ..set }).await;
    }
}

/// Both cameras have the new rate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_second_camera_is_the_main_one_and_takes_another_rate() {
    if isolated() {
        ODD.set((HD.0, HD.1, 25)).unwrap();
        REAR_RANGE.set((25, 30)).unwrap();
        set_up(HD, 30);
        the_second_camera_is_picked(json!({"framerate":25}), |set| Set { rate: 25, ..set }).await;
    }
}

async fn restart_with_auto(stage: &Stage) {
    stage.stop().await.unwrap();
    let mut choice = layout();
    choice["input_id"] = Value::Null;
    camera_pictures::forget();
    stage.expects();
    start_at(&stage.engine, "1280x720", choice).await;
    stage.rests().await;
}

/// A layout has no named main camera, from the start or since a change while it was away. The camera comes back
/// into the layout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_with_an_automatic_main_camera_returns() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for from_the_start in [true, false] {
        let mut stage = layout_beside(2).await;
        if from_the_start {
            restart_with_auto(&stage).await;
        }
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.unplug(MAIN);
        for _ in 0..4 {
            stage.half_a_minute().await;
        }
        if !from_the_start {
            let automatic = json!({"input_id":null,"pipeline":"auto"});
            let phase = stage.change(&automatic).await;
            assert_eq!(phase, Some(ConfigChangePhase::Applied));
        }
        assert_eq!(stage.camera_on_air(), Some(SECOND));
        assert!(stage.viewers_see().await.unwrap() == Some(Look::one(SECOND)));
        stage.plug_in(MAIN, false);
        for _ in 0..8 {
            stage.half_a_minute().await;
        }
        assert_eq!(stage.camera_on_air(), Some(MAIN));
        stage.has_the_layout(true).unwrap();
        let expected = Look {
            main: Some(MAIN),
            inset: Some(SECOND),
        };
        assert!(stage.viewers_see().await.unwrap() == Some(expected));
        {
            let inner = stage.engine.inner.lock();
            assert_eq!(inner.current_stream(), Some(stream));
            assert_eq!(inner.intent.intended.as_ref().unwrap().input_id, None);
        }
        stage.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn choosing_the_returned_auto_camera_as_inset_keeps_the_cover_as_main() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for queued in [false, true] {
        let mut stage = layout_beside(if queued { 3 } else { 2 }).await;
        restart_with_auto(&stage).await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        let original = Look {
            main: Some(MAIN),
            inset: Some(SECOND),
        };
        assert!(stage.viewers_see().await.unwrap() == Some(original));
        stage.unplug(MAIN);
        for _ in 0..4 {
            stage.half_a_minute().await;
        }
        assert!(stage.viewers_see().await.unwrap() == Some(Look::one(SECOND)));
        stage.plug_in(MAIN, queued);
        let front = stage.cameras[MAIN].id.clone();
        {
            let mut inner = stage.engine.inner.lock();
            assert_eq!(inner.intent.intended.as_ref().unwrap().input_id, None);
            let session = inner.session.as_ref().unwrap();
            let pick = session.cameras.pick().unwrap();
            assert_eq!(pick.id(), front);
            assert!(pick.is_back());
            let since = session.rebind.as_ref().unwrap().committed_at[&front];
            let ms = if queued { 3000 } else { 2999 };
            composition_suspend_tick_at(&mut inner, since + Duration::from_millis(ms));
            assert_eq!(inner.intent.pending.is_some(), queued);
        }
        if queued {
            assert_queued_pair(&stage, MAIN, SECOND);
        }
        let swapped = Look {
            main: Some(SECOND),
            inset: Some(MAIN),
        };
        camera_pictures::expect(vec![(1, Look::one(SECOND)), (2, swapped)]);
        let edit = json!({"composition":{"layout":"pip-top-right","secondary_input_id":front}});
        assert_eq!(stage.change(&edit).await, Some(ConfigChangePhase::Applied));
        assert!(stage.viewers_see().await.unwrap() == Some(Look::one(SECOND)));
        if queued {
            assert_eq!(
                stage.change(&impossible_alone()).await,
                Some(ConfigChangePhase::Reverted)
            );
        }
        {
            let mut inner = stage.engine.inner.lock();
            assert!(inner.intent.pending.is_none());
            assert!(inner.intent.waiting_for_inset);
            let session = inner.session.as_ref().unwrap();
            assert_eq!(session.cameras.pick().unwrap().id(), "rear");
            let since = session.rebind.as_ref().unwrap().committed_at["rear"];
            composition_suspend_tick_at(&mut inner, since + Duration::from_millis(2999));
            assert!(inner.intent.pending.is_none());
            composition_suspend_tick_at(&mut inner, since + Duration::from_secs(3));
            assert!(inner.intent.pending.is_some());
        }
        assert_queued_pair(&stage, SECOND, MAIN);
        run_pending(&stage.engine).await;
        stage.rests().await;
        stage.half_a_minute().await;
        assert!(stage.viewers_see().await.unwrap() == Some(swapped));
        {
            let inner = stage.engine.inner.lock();
            let own = inner.intent.intended.as_ref().unwrap();
            assert_eq!(own.input_id, None);
            assert_eq!(own.composition.as_ref().unwrap().secondary_input_id, front);
            assert_eq!(inner.current_stream(), Some(stream));
            assert!(inner.intent.pending.is_none());
            assert!(inner.intent.projection_kind().is_none());
            let encode = inner.session.as_ref().unwrap().active_encode();
            assert_eq!(encode.active_input.as_deref(), Some("rear"));
            let capture = encode.capture.unwrap();
            assert_eq!(capture.state, cerastream_ipc::events::CaptureState::Normal);
            assert!(capture.suspension.is_none());
            assert!(capture.live_inputs.contains(&front));
            assert!(capture.live_inputs.iter().any(|id| id == "rear"));
        }
        stage.stop().await.unwrap();
    }
}

/// The main camera drops as the undo of a change opens it. The second one goes on air alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_goes_on_if_its_main_camera_drops_in_an_undo() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for (cameras, time) in [(2, 1), (2, 2), (3, 2)] {
        for delta in [impossible(), impossible_alone()] {
            let mut stage = layout_beside(cameras).await;
            stage.unplug_as_it_opens(MAIN, time);
            let phase = stage.change(&delta).await;
            assert_eq!(phase, Some(ConfigChangePhase::Reverted));
            assert!(stage.dropped(MAIN), "the undo opens the main camera");
            stage.settle().await.unwrap();
            assert_eq!(stage.camera_on_air(), Some(SECOND));
            returns(stage).await;
        }
    }
}

/// The main camera of a layout is unplugged, and a change that no camera can do is undone. The second one stays
/// on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_without_the_main_camera_of_a_layout_keeps_the_second_one_on_air() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for cameras in [2, 3] {
        for delta in [impossible_alone(), impossible()] {
            let mut stage = layout_beside(cameras).await;
            let stream = stage.engine.inner.lock().current_stream().unwrap();
            stage.unplug(MAIN);
            stage.settle().await.unwrap();
            stage.is_undone(delta).await.unwrap();
            stage.settle().await.unwrap();
            assert_eq!(stage.camera_on_air(), Some(SECOND));
            assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
            let proven = stage.engine.known_good_confirmed().unwrap();
            assert_eq!(proven.input_id.as_deref(), Some("rear"));
            assert!(proven.composition.is_none());
            returns(stage).await;
        }
    }
}

/// The main camera of a layout is away, and the second one drops as a change opens it. The stream goes on, black
/// or with a third camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_goes_on_if_its_last_camera_drops_in_a_change() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for (cameras, time, on_air) in [(2, 1, None), (2, 2, None), (3, 2, Some(THIRD))] {
        let mut stage = layout_beside(cameras).await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.unplug(MAIN);
        stage.settle().await.unwrap();
        stage.unplug_as_it_opens(SECOND, time);
        let phase = stage.change(&encoder()).await;
        assert!(stage.dropped(SECOND), "the change opens the second camera");
        assert_eq!(phase, Some(ConfigChangePhase::Reverted));
        stage.settle().await.unwrap();
        assert_eq!(stage.camera_on_air(), on_air);
        assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
        // Black proves no camera. Only a moving spare can replace rear as the way back.
        let proven = stage.engine.known_good_confirmed().unwrap();
        let last = on_air.unwrap_or(SECOND);
        assert_eq!(proven.input_id.as_ref(), Some(&stage.cameras[last].id));
        assert!(proven.composition.is_none());
        returns(stage).await;
    }
}

/// The second camera is away. The main one is on air at once after an undo, not black and not a third camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_without_the_second_camera_of_a_layout_keeps_the_main_one_on_air() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for cameras in [2, 3] {
        for noticed in [true, false] {
            let mut stage = layout_beside(cameras).await;
            if noticed {
                stage.unplug(SECOND);
            } else {
                stage.pull(SECOND);
            }
            stage.is_undone(impossible_alone()).await.unwrap();
            stage.settle().await.unwrap();
            returns(stage).await;
        }
    }
}

fn front_without_rear(stage: &Stage) {
    use cerastream_ipc::error::CaptureCause;
    use cerastream_ipc::events::{CaptureState, DegradedInput};

    let inner = stage.engine.inner.lock();
    let encode = inner.session.as_ref().unwrap().active_encode();
    assert_eq!(encode.active_input.as_deref(), Some("front"));
    let capture = encode.capture.unwrap();
    assert_eq!(capture.state, CaptureState::Degraded);
    assert!(capture.live_inputs.iter().any(|id| id == "front"));
    assert_eq!(
        capture.degraded_inputs,
        [DegradedInput {
            input_id: "rear".into(),
            cause: Some(CaptureCause::SecondaryUnavailable),
        }]
    );
    assert_eq!(capture.suspension, None);
    let proven = stage.engine.known_good_confirmed().unwrap();
    assert_eq!(proven.input_id.as_deref(), Some("front"));
    assert!(proven.composition.is_none());
}

/// The second camera of a layout is away. A change that the main one can do is applied, and the layout returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_without_the_second_camera_of_a_layout_is_applied() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for cameras in [2, 3] {
        let mut stage = layout_beside(cameras).await;
        stage.unplug(SECOND);
        stage.settle().await.unwrap();
        let next = Set {
            encoder: "auto",
            ..stage.set.clone()
        };
        stage.applies(encoder(), next).await.unwrap();
        front_without_rear(&stage);
        returns(stage).await;
    }
}

/// The engine does not report the main camera as gone if it is the second one of the layout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_without_the_second_camera_does_not_miss_the_main_one() {
    use cerastream_ipc::events::SuspensionKind::CompositionPrimaryAbsent;
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.unplug(SECOND);
    stage.is_undone(impossible_alone()).await.unwrap();
    let suspension = stage.engine.inner.lock().intent.suspension;
    let says = suspension.map(|own| own.suspension_kind);
    assert_ne!(says, Some(CompositionPrimaryAbsent));
    front_without_rear(&stage);
    returns(stage).await;
}

/// Undo goes straight back to a proven single camera after an earlier edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_to_the_proven_main_still_reports_the_missing_inset() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.unplug(SECOND);
    stage.settle().await.unwrap();
    let next = Set {
        encoder: "auto",
        ..stage.set.clone()
    };
    stage.applies(encoder(), next).await.unwrap();
    front_without_rear(&stage);
    stage.is_undone(impossible_alone()).await.unwrap();
    front_without_rear(&stage);
    returns(stage).await;
}

/// Keep the running picture separate from the pair saved for return.
async fn front_picture(stage: &Stage, desired: usize, composed: bool) {
    ordered_picture(stage, MAIN, desired, composed).await;
}

async fn ordered_picture(stage: &Stage, main: usize, desired: usize, composed: bool) {
    use cerastream_ipc::events::SuspensionKind::CompositionPrimaryAbsent;

    let name = stage.cameras[main].id.as_str();
    {
        let inner = stage.engine.inner.lock();
        let intended = inner.intent.intended.as_ref().unwrap();
        assert_eq!(intended.pipeline, "auto");
        assert_eq!(intended.input_id.as_deref(), Some(name));
        assert_eq!(
            intended.composition.as_ref().unwrap().secondary_input_id,
            stage.cameras[desired].id
        );
        let encode = inner.session.as_ref().unwrap().active_encode();
        assert_eq!(encode.active_input.as_deref(), Some(name));
        let capture = encode.capture.unwrap();
        assert!(capture.live_inputs.iter().any(|id| id == name));
        assert!(!capture.degraded_inputs.iter().any(|d| d.input_id == name));
        println!("main={name}, inset={desired}, composed={composed}, capture={capture:?}");
        assert_ne!(
            capture.suspension.map(|s| s.kind),
            Some(CompositionPrimaryAbsent)
        );
        if composed {
            assert!(capture.live_inputs.contains(&stage.cameras[desired].id));
            assert!(inner.intent.projection_kind().is_none());
        }
    }
    stage.has_the_layout(composed).unwrap();
    let expected = Look {
        main: Some(main),
        inset: composed.then_some(desired),
    };
    let actual = stage.viewers_see().await.unwrap().unwrap();
    assert!(actual == expected, "saw {actual}, wanted {expected}");
}

/// Exercise the real planner on both sides of the later camera's stability deadline.
async fn front_layout_returns(stage: &Stage, inset: usize) {
    ordered_layout_returns(stage, MAIN, inset).await;
}

async fn ordered_layout_returns(stage: &Stage, main: usize, inset: usize) {
    let pair = Look {
        main: Some(main),
        inset: Some(inset),
    };
    camera_pictures::expect(vec![(1, Look::one(main)), (2, pair)]);
    let since = {
        let inner = stage.engine.inner.lock();
        let times = &inner
            .session
            .as_ref()
            .unwrap()
            .rebind
            .as_ref()
            .unwrap()
            .committed_at;
        let primary = times[&stage.cameras[main].id];
        times
            .get(&stage.cameras[inset].id)
            .map_or(primary, |at| primary.max(*at))
    };
    for ms in [2999, 3000] {
        if ms == 3000 {
            ordered_picture(stage, main, inset, false).await;
        }
        let mut inner = stage.engine.inner.lock();
        composition_suspend_tick_at(&mut inner, since + Duration::from_millis(ms));
        assert_eq!(inner.intent.pending.is_some(), ms == 3000, "at {ms} ms");
    }
    assert_queued_pair(stage, main, inset);
    run_pending(&stage.engine).await;
    stage.rests().await;
    ordered_picture(stage, main, inset, true).await;
}

async fn missing_inset() -> Stage {
    let mut stage = layout_beside(3).await;
    stage.unplug(SECOND);
    stage.settle().await.unwrap();
    let next = Set {
        encoder: "auto",
        ..stage.set.clone()
    };
    stage.applies(encoder(), next).await.unwrap();
    front_without_rear(&stage);
    stage
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_resume_keeps_the_main_when_the_inset_drops_again() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    // Uninterrupted return, lost at dispatch, and reopened before dispatch.
    for (lost, reopened) in [(false, false), (true, false), (true, true)] {
        let mut stage = missing_inset().await;
        let engine = Arc::clone(&stage.engine);
        let graph = || {
            let inner = engine.inner.lock();
            (
                inner.counter,
                inner.session.as_ref().unwrap().pipeline.clone(),
            )
        };
        let original = graph();
        let start = Instant::now() + stage.ahead + Duration::from_secs(5);
        rebind_at(&stage, start);
        stage.plug_in(SECOND, false);
        front_picture(&stage, SECOND, false).await;
        {
            let mut inner = engine.inner.lock();
            composition_suspend_tick_at(&mut inner, start + Duration::from_secs(3));
            assert_eq!(
                inner.intent.pending.as_ref().unwrap().kind,
                TransitionKind::Resume
            );
            assert_eq!(inner.intent.resume_attempts, 0);
        }
        if lost {
            stage.unplug(SECOND);
            assert!(engine
                .inner
                .lock()
                .session
                .as_ref()
                .unwrap()
                .cameras
                .is_lost("rear"));
            rebind_at(&stage, start + Duration::from_secs(4));
            if reopened {
                stage.plug_in(SECOND, false);
            }
        }
        run_pending(&engine).await;
        stage.rests().await;
        if lost {
            assert_eq!(
                graph(),
                original,
                "stale Resume retired the working main; reopened={reopened}"
            );
            {
                let inner = engine.inner.lock();
                assert!(inner.intent.pending.is_none());
                assert_eq!(inner.intent.resume_attempts, 0);
            }
            front_picture(&stage, SECOND, false).await;
            if !reopened {
                stage.plug_in(SECOND, false);
            }
            // The fresh open must wait 2999 ms and qualify at 3000, not 30 seconds.
            front_layout_returns(&stage, SECOND).await;
        } else {
            front_picture(&stage, SECOND, true).await;
        }
        assert_ne!(graph(), original);
        stage.stop().await.unwrap();
    }
}

async fn new_main(inset: usize, already_back: bool) {
    let mut stage = missing_inset().await;
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    if already_back {
        stage.plug_in(SECOND, false);
        assert_queued_pair(&stage, MAIN, SECOND);
    }
    let mut edit = json!({"input_id":"third"});
    if inset == MAIN {
        edit["composition"] = json!({"secondary_input_id":"front","layout":"pip-top-right"});
    }
    camera_pictures::expect(vec![(1, Look::one(THIRD))]);
    assert_eq!(stage.change(&edit).await, Some(ConfigChangePhase::Applied));
    ordered_picture(&stage, THIRD, inset, false).await;
    let saved = stage.engine.known_good_confirmed().unwrap();
    assert_eq!(saved.input_id.as_deref(), Some("third"));
    assert!(saved.composition.is_none());
    if inset == SECOND && !already_back {
        stage.plug_in(SECOND, false);
    }
    ordered_layout_returns(&stage, THIRD, inset).await;
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

fn assert_queued_pair(stage: &Stage, main: usize, inset: usize) {
    let mut inner = stage.engine.inner.lock();
    composition_suspend_tick_at(&mut inner, Instant::now() + Duration::from_secs(60));
    let pending = inner.intent.pending.as_ref();
    let next = &pending.expect("the pair was stranded").projection;
    let layout = next.composition.as_ref().unwrap();
    assert_eq!(next.input_id.as_ref(), Some(&stage.cameras[main].id));
    assert_eq!(layout.secondary_input_id, stage.cameras[inset].id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_on_the_new_main_keeps_its_layout() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = missing_inset().await;
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    camera_pictures::expect(vec![(1, Look::one(THIRD))]);
    let pick = json!({"input_id":"third"});
    assert_eq!(stage.change(&pick).await, Some(ConfigChangePhase::Applied));
    ordered_picture(&stage, THIRD, SECOND, false).await;
    assert_eq!(
        stage.change(&impossible_alone()).await,
        Some(ConfigChangePhase::Reverted)
    );
    ordered_picture(&stage, THIRD, SECOND, false).await;
    stage.plug_in(SECOND, false);
    ordered_layout_returns(&stage, THIRD, SECOND).await;
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_pick_while_waiting_for_the_inset_restores_the_pair() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for back in [false, true] {
        let mut stage = missing_inset().await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        if back {
            stage.plug_in(SECOND, false);
        }
        let automatic = json!({"input_id":null});
        assert_eq!(
            stage.change(&automatic).await,
            Some(ConfigChangePhase::Applied)
        );
        assert!(stage.viewers_see().await.unwrap() == Some(Look::one(MAIN)));
        if !back {
            stage.plug_in(SECOND, false);
        }
        assert_queued_pair(&stage, MAIN, SECOND);
        run_pending(&stage.engine).await;
        stage.rests().await;
        let pair = Look {
            main: Some(MAIN),
            inset: Some(SECOND),
        };
        assert!(stage.viewers_see().await.unwrap() == Some(pair));
        {
            let inner = stage.engine.inner.lock();
            assert_eq!(inner.current_stream().as_ref(), Some(&stream));
            assert_eq!(inner.intent.intended.as_ref().unwrap().input_id, None);
            assert!(inner.intent.projection_kind().is_none());
        }
        stage.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_switch_and_stop_cancel_the_queued_inset() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for action in ["remove", "switch", "stop"] {
        let mut stage = missing_inset().await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.plug_in(SECOND, false);
        assert_queued_pair(&stage, MAIN, SECOND);
        if action != "stop" {
            let target = if action == "switch" { THIRD } else { MAIN };
            camera_pictures::expect(vec![(1, Look::one(target))]);
            if action == "switch" {
                switch(&stage.engine, "third").await;
                stage.rests().await;
            } else {
                let off = json!({"composition":null});
                assert_eq!(stage.change(&off).await, Some(ConfigChangePhase::Applied));
            }
            assert!(stage.viewers_see().await.unwrap() == Some(Look::one(target)));
            let mut inner = stage.engine.inner.lock();
            composition_suspend_tick_at(&mut inner, Instant::now() + Duration::from_secs(60));
            assert_eq!(inner.current_stream().as_ref(), Some(&stream));
            let intended = inner.intent.intended.as_ref().unwrap();
            assert!(intended.composition.is_none());
            assert!(inner.intent.pending.is_none());
            assert!(inner.intent.projection_kind().is_none());
        }
        stage.stop().await.unwrap();
        let inner = stage.engine.inner.lock();
        assert!(inner.intent.pending.is_none());
        assert!(inner.intent.projection_kind().is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_main_keeps_the_inherited_missing_inset() {
    if isolated() {
        set_up(HD, 30);
        new_main(SECOND, false).await;
        new_main(SECOND, true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_main_with_an_available_inset_restores_both_roles() {
    if isolated() {
        set_up(HD, 30);
        new_main(MAIN, false).await;
        new_main(MAIN, true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_the_automatic_main_keeps_the_missing_inset() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.stop().await.unwrap();
    let mut choice = layout();
    choice["input_id"] = Value::Null;
    camera_pictures::forget();
    stage.expects();
    start_at(&stage.engine, "1280x720", choice).await;
    stage.rests().await;
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    assert_eq!(stage.camera_on_air(), Some(MAIN));
    stage.viewers_see().await.unwrap().unwrap();
    stage.unplug(SECOND);
    stage.rests().await;
    let edit = json!({"input_id":"front","pipeline":"auto"});
    assert_eq!(stage.change(&edit).await, Some(ConfigChangePhase::Applied));
    front_picture(&stage, SECOND, false).await;
    assert!(stage.engine.inner.lock().intent.waiting_for_inset);
    front_without_rear(&stage);
    stage.plug_in(SECOND, false);
    front_layout_returns(&stage, SECOND).await;
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

async fn ready_inset_while_front_plays(inset: usize) {
    set_up(HD, 30);
    let mut stage = layout_beside(inset + 1).await;
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    stage.unplug(SECOND);
    stage.settle().await.unwrap();
    let next = Set {
        encoder: "auto",
        ..stage.set.clone()
    };
    stage.applies(encoder(), next).await.unwrap();
    front_without_rear(&stage);
    let mut early = false;
    let edit = if inset == THIRD {
        json!({"composition":{"layout":"pip-top-right","secondary_input_id":"third"}})
    } else {
        stage.plug_in(SECOND, false);
        let mut inner = stage.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let since = session.rebind.as_ref().unwrap().committed_at["rear"];
        composition_suspend_tick_at(&mut inner, since + Duration::from_millis(2999));
        early = inner.intent.pending.is_some();
        println!("pending before the reopened inset settles: {early}");
        json!({"codec":"h264"})
    };
    assert_eq!(stage.change(&edit).await, Some(ConfigChangePhase::Applied));
    front_picture(&stage, inset, false).await;
    assert!(!early, "the reopened inset has not settled yet");
    front_layout_returns(&stage, inset).await;
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn choosing_a_ready_third_inset_does_not_lose_front() {
    if isolated() {
        ready_inset_while_front_plays(THIRD).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuilding_before_the_reopened_inset_settles_does_not_lose_front() {
    if isolated() {
        ready_inset_while_front_plays(SECOND).await;
    }
}

/// Both cameras of a layout are unplugged, and there is no other one, so a change finds none. It is undone, and
/// the camera that is back first goes on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_finds_no_camera_is_undone_and_either_one_comes_back() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for first in [MAIN, SECOND] {
        let mut stage = layout_beside(2).await;
        stage.pull(MAIN);
        stage.pull(SECOND);
        let phase = stage.change(&json!({"composition":null})).await;
        assert_eq!(phase, Some(ConfigChangePhase::Reverted));
        stage.settle().await.unwrap();
        stage.plug_in(first, false);
        stage.settle().await.unwrap();
        assert_eq!(stage.camera_on_air(), Some(first));
        returns(stage).await;
    }
}

/// The real compositor must show both fresh camera marks, not just two open legs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_suspend_keeps_both_reopened_pictures_on_the_same_graph() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = Stage::start(2, true, false).await;
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    camera_pictures::arrives(pair).await.unwrap();
    let engine = Arc::clone(&stage.engine);
    let pipeline = || {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .pipeline
            .clone()
    };
    let original = pipeline();
    stage.unplug(MAIN);
    composition_suspend_tick_at(
        &mut engine.inner.lock(),
        Instant::now() + Duration::from_secs(3),
    );
    assert_eq!(
        engine.inner.lock().intent.pending.as_ref().unwrap().kind,
        TransitionKind::Suspend
    );
    // Reopening the primary invalidates the old aggregator inset pad.
    // Prove the main by itself on that pass, then both cameras on the next.
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    stage.cameras[MAIN].plugged = true;
    GONE.lock().retain(|id| id != "front");
    stage.list();
    engine.settled_rebind_tick();
    assert_eq!(stage.viewers_see().await.unwrap(), Some(Look::one(MAIN)));
    camera_pictures::expect(vec![(1, pair)]);
    engine.settled_rebind_tick();
    assert_eq!(stage.look().unwrap(), Some(pair), "both inputs reopened");
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        for leg in &session.legs {
            assert_eq!(
                leg.sink_pad.property::<u32>("zorder"),
                u32::from(leg.id == "rear"),
                "{}",
                leg.id
            );
        }
    }
    camera_pictures::arrives(pair).await.unwrap();
    run_pending(&engine).await;
    assert_eq!(pipeline(), original);
    camera_pictures::arrives(pair).await.unwrap();
    stage.stop().await.unwrap();
}

/// Both cameras of a layout are unplugged, and a third one covers for them until they are back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_third_camera_covers_for_both_cameras_of_a_layout() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for (first, then) in [(MAIN, SECOND), (SECOND, MAIN)] {
        let mut stage = layout_beside(3).await;
        stage.unplug(first);
        stage.settle().await.unwrap();
        stage.unplug(then);
        stage.settle().await.unwrap();
        assert_eq!(stage.camera_on_air(), Some(THIRD));
        returns(stage).await;
    }
}

/// The second camera of a layout drops as a change or its undo opens it. The main one goes on air alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_goes_on_if_its_second_camera_drops() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for (cameras, time) in [(2, 1), (2, 2), (3, 2)] {
        for delta in [encoder(), impossible(), impossible_alone()] {
            let mut stage = layout_beside(cameras).await;
            stage.unplug_as_it_opens(SECOND, time);
            let phase = stage.change(&delta).await;
            assert!(stage.dropped(SECOND), "the change opens the second camera");
            if phase == Some(ConfigChangePhase::Applied) && delta == encoder() {
                stage.set.encoder = "auto";
            } else {
                assert_eq!(phase, Some(ConfigChangePhase::Reverted), "{delta}");
            }
            stage.settle().await.unwrap();
            assert_eq!(stage.camera_on_air(), Some(MAIN));
            returns(stage).await;
        }
    }
}

/// The second camera drops as the layout returns. The main one is on air, and the picture is never black.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_that_returns_without_its_second_camera_is_never_black() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(2).await;
    stage.unplug(MAIN);
    stage.settle().await.unwrap();
    stage.plug_in(MAIN, false);
    stage.unplug_as_it_opens(SECOND, 2);
    for _ in 0..8 {
        stage.half_a_minute().await;
        camera_pictures::none_was_wrong().unwrap();
        assert!(stage.camera_on_air().is_some(), "the main camera works");
    }
    assert!(stage.dropped(SECOND), "the layout opens the second camera");
    stage.settle().await.unwrap();
    returns(stage).await;
}

/// Both cameras of a layout are away, and a third one covers. Whichever of the two is back first goes on air,
/// also after a change in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_third_camera_covers_only_until_one_of_a_layout_is_back() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for (first, changes) in [(MAIN, false), (SECOND, false), (SECOND, true)] {
        let mut stage = layout_beside(3).await;
        stage.unplug(MAIN);
        stage.unplug(SECOND);
        stage.settle().await.unwrap();
        assert_eq!(stage.camera_on_air(), Some(THIRD));
        if changes {
            let next = Set {
                encoder: "auto",
                ..stage.set.clone()
            };
            stage.applies(encoder(), next).await.unwrap();
        }
        stage.plug_in(first, false);
        stage.settle().await.unwrap();
        assert_eq!(stage.camera_on_air(), Some(first));
        returns(stage).await;
    }
}

fn rebind_at(stage: &Stage, now: Instant) {
    let mut inner = stage.engine.inner.lock();
    let session = inner.session.as_mut().unwrap();
    session.rebind.as_mut().unwrap().test_clock = Some(Arc::new(move || now));
    drop(inner);
    stage.engine.settled_rebind_tick();
}

/// Front takes over from third, but no new picture can cross the selection yet.
async fn withheld_return() -> (Stage, gst::Pad, gst::PadProbeId) {
    let mut stage = layout_beside(3).await;
    stage.unplug(MAIN);
    stage.unplug(SECOND);
    stage.settle().await.unwrap();
    let next = Set {
        encoder: "auto",
        ..stage.set.clone()
    };
    stage.applies(encoder(), next).await.unwrap();
    let start = Instant::now() + stage.ahead;
    rebind_at(&stage, start);
    stage.plug_in(MAIN, true);
    rebind_at(&stage, start + Duration::from_millis(2999));
    camera_pictures::arrives(Look::one(THIRD)).await.unwrap();
    let pad = {
        let inner = stage.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session.switch.as_ref().unwrap().static_pad("src").unwrap()
    };
    // Block probes run before the selector's admission counter.
    let probe = pad
        .add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            |_, _| gst::PadProbeReturn::Drop,
        )
        .unwrap();
    rebind_at(&stage, start + Duration::from_secs(3));
    assert_eq!(stage.on_air().as_deref(), Some("front-2"));
    stage.engine.set_bus(cerastream_ipc::EventBus::new());
    (stage, pad, probe)
}

async fn poll_pending(mut call: std::pin::Pin<&mut impl std::future::Future>) {
    std::future::poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

fn pending_cut(engine: &Engine) {
    let inner = engine.inner.lock();
    assert!(inner.change_in_flight);
    let session = inner.session.as_ref().unwrap();
    assert!(!session.picture.proved(&session.picture.graph.state.lock()));
    let good = engine.known_good.lock();
    assert!(good.has_candidate());
    assert_eq!(good.confirmed().unwrap().input_id.as_deref(), Some("third"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unscoped_stop_cannot_prove_a_layout_cut_for_apply() {
    use tokio::sync::broadcast::error::TryRecvError;

    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let (stage, pad, probe) = withheld_return().await;
    let engine = &stage.engine;
    let mut events = engine.bus.get().unwrap().subscribe();
    let (generation, graph) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (inner.counter, session.picture.graph.clone())
    };
    let delta = serde_json::from_value(json!({"composition":null})).unwrap();
    let mut apply = Box::pin(engine.change_config(delta));
    poll_pending(apply.as_mut()).await;
    pending_cut(engine);
    let mut stop = Box::pin(engine.stop(None));
    poll_pending(stop.as_mut()).await;
    {
        let inner = engine.inner.lock();
        assert!(inner.intent.projection_kind().is_none());
        assert_eq!(inner.untargeted_stops, 1);
    }
    let result = tokio::time::timeout(Duration::from_secs(1), apply)
        .await
        .expect("the cancelled wait must not spend the three-second gate");
    let after = engine.inner.lock().counter;
    let original = engine
        .inner
        .lock()
        .session
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(&graph, &s.picture.graph));
    pad.remove_probe(probe);
    let stopped = stop.await.unwrap();
    assert_eq!(stopped.state, StreamState::Idle);
    assert!(engine.inner.lock().session.is_none());
    let mut phases = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => {
                if let Event::ConfigChange { phase, .. } = &event.params {
                    phases.push(*phase);
                }
            }
            Err(TryRecvError::Empty) => break,
            Err(error) => panic!("lost event: {error}"),
        }
    }
    println!("cut: {result:?}, phases={phases:?}, graphs={generation}->{after}, {stopped:?}");
    assert!(phases.is_empty());
    assert_eq!(after, generation);
    assert!(original);
    assert_eq!(
        engine.known_good_confirmed().unwrap().input_id.as_deref(),
        Some("third")
    );
    assert!(matches!(result, Err(EngineError::ParamsInvalid(reason)) if reason == "no_known_good"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_cut_must_prove_its_own_picture_before_undo() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let (stage, pad, probe) = withheld_return().await;
    let engine = &stage.engine;
    let stream = engine.inner.lock().current_stream().unwrap();
    let delta = serde_json::from_value(impossible_alone()).unwrap();
    let mut apply = Box::pin(engine.change_config(delta));
    poll_pending(apply.as_mut()).await;
    pending_cut(engine);
    pad.remove_probe(probe);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    let result = apply.await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    stage.is_right().await.unwrap();
    let saved = engine.known_good_confirmed().unwrap();
    assert_eq!(saved.input_id.as_deref(), Some("front-2"));
    assert!(saved.composition.is_none());
    assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_or_targeted_stop_cancels_a_pending_layout_cut() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for cause in [None, Some("client"), Some("operator")] {
        let (stage, pad, probe) = withheld_return().await;
        let engine = &stage.engine;
        let stream = engine.inner.lock().current_stream().unwrap().0;
        let generation = engine.inner.lock().counter;
        let delta = serde_json::from_value(json!({"composition":null})).unwrap();
        let mut apply = Box::pin(engine.change_config(delta));
        poll_pending(apply.as_mut()).await;
        pending_cut(engine);
        if let Some(cause) = cause {
            engine.clone().serving();
            let request = json!({"attempt_id":stream,"cause":cause});
            let mut stop = Box::pin(engine.stop(Some(serde_json::from_value(request).unwrap())));
            poll_pending(stop.as_mut()).await;
            assert!(matches!(apply.await, Err(EngineError::NotStreaming)));
            pad.remove_probe(probe);
            let stopped = stop.await.unwrap();
            assert_eq!(stopped.state, StreamState::Idle);
            assert_eq!(
                stopped.outcome,
                Some(cerastream_ipc::messages::TargetedStopOutcome::Released)
            );
            engine.close_runner().await;
        } else {
            // Reaffirming the selected ID is still a new operator decision.
            switch(engine, "front-2").await;
            assert!(matches!(apply.await, Err(EngineError::NotStreaming)));
            pad.remove_probe(probe);
            assert!(!engine.known_good.lock().has_candidate());
            let intended = engine.inner.lock().intent.intended.clone().unwrap();
            assert!(intended.composition.is_none());
            assert_eq!(intended.input_id.as_deref(), Some("front-2"));
            camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
            stage.stop().await.unwrap();
        }
        assert_eq!(engine.inner.lock().counter, generation);
        assert!(engine.inner.lock().session.is_none());
        assert_eq!(
            engine.known_good_confirmed().unwrap().input_id.as_deref(),
            Some("third")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_cut_that_never_proves_keeps_the_original_graph() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let (stage, pad, probe) = withheld_return().await;
    let engine = &stage.engine;
    let generation = engine.inner.lock().counter;
    let delta = serde_json::from_value(json!({"composition":null})).unwrap();
    let mut apply = Box::pin(engine.change_config(delta));
    poll_pending(apply.as_mut()).await;
    pending_cut(engine);
    let result = tokio::time::timeout(Duration::from_secs(5), apply)
        .await
        .expect("one preflight deadline");
    assert!(matches!(result, Err(EngineError::ParamsInvalid(reason)) if reason == "no_known_good"));
    assert_eq!(engine.inner.lock().counter, generation);
    assert_eq!(
        engine.known_good_confirmed().unwrap().input_id.as_deref(),
        Some("third")
    );
    pad.remove_probe(probe);
    stage.rests().await;
    stage.is_right().await.unwrap();
    stage.stop().await.unwrap();
}

/// The first return replaces the spare. The next return restores the pair, not another single shot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_layout_return_waits_its_own_three_seconds_after_an_edit() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    layout_returns(&[(MAIN, SECOND), (SECOND, MAIN)], None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_keeps_the_main_that_replaced_a_spare() {
    if isolated() {
        set_up(HD, 30);
        layout_returns(&[(MAIN, SECOND)], Some(impossible_alone())).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_keeps_the_inset_that_replaced_a_spare() {
    if isolated() {
        set_up(HD, 30);
        layout_returns(&[(SECOND, MAIN)], Some(impossible())).await;
    }
}

async fn first_return_replaces_spare(stage: &Stage, start: Instant, first: usize) {
    for (ms, expected) in [(2999, THIRD), (3000, first)] {
        let now = start + Duration::from_millis(ms);
        rebind_at(stage, now);
        {
            let mut inner = stage.engine.inner.lock();
            composition_suspend_tick_at(&mut inner, now);
            assert!(inner.intent.pending.is_none());
        }
        assert_eq!(stage.camera_on_air(), Some(expected));
        camera_pictures::arrives(Look::one(expected)).await.unwrap();
        if ms == 2999 {
            stage.engine.known_good_tick();
            let saved = stage.engine.known_good_confirmed().unwrap();
            assert_eq!(saved.input_id.as_deref(), Some("third"));
            assert!(saved.composition.is_none());
        }
    }
}

async fn layout_returns(orders: &[(usize, usize)], edit: Option<Value>) {
    use cerastream_ipc::events::{CaptureState, SuspensionKind};

    for &(first, last) in orders {
        let mut stage = layout_beside(3).await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.unplug(MAIN);
        stage.unplug(SECOND);
        stage.settle().await.unwrap();
        let next = Set {
            encoder: "auto",
            ..stage.set.clone()
        };
        stage.applies(encoder(), next).await.unwrap();
        let start = Instant::now() + stage.ahead;
        rebind_at(&stage, start);
        stage.plug_in(first, first == MAIN);
        first_return_replaces_spare(&stage, start, first).await;
        stage.cameras[first].works = true;
        if let Some(delta) = &edit {
            stage.rests().await;
            let status = |stage: &Stage| {
                let inner = stage.engine.inner.lock();
                assert!(inner.intent.pending.is_none());
                let encode = inner.session.as_ref().unwrap().active_encode();
                let capture = encode.capture.unwrap();
                println!("gap {:?}: {capture:?}", encode.active_input);
                (encode.active_input, capture)
            };
            let before = status(&stage);
            let saved = stage.engine.known_good_confirmed().unwrap();
            let undone = stage.is_undone(delta.clone()).await;
            let after = status(&stage);
            undone.unwrap();
            for (active, capture) in [before, after] {
                assert_eq!(active.as_ref(), Some(&stage.cameras[first].id));
                assert_eq!(capture.state, CaptureState::Degraded);
                assert!(capture.live_inputs.contains(&stage.cameras[first].id));
                assert!(capture.live_inputs.contains(&stage.cameras[THIRD].id));
                assert_eq!(capture.degraded_inputs.len(), 1);
                let lost = &capture.degraded_inputs[0];
                assert_eq!(lost.input_id, stage.cameras[last].id);
                assert_eq!(
                    lost.cause,
                    (last == SECOND)
                        .then_some(cerastream_ipc::error::CaptureCause::SecondaryUnavailable)
                );
                assert_eq!(
                    capture.suspension.map(|s| s.kind),
                    (first == SECOND).then_some(SuspensionKind::CompositionPrimaryAbsent)
                );
            }
            assert_eq!(saved.input_id.as_ref(), Some(&stage.cameras[first].id));
            assert!(saved.composition.is_none());
        }
        let back = start + Duration::from_secs(5);
        rebind_at(&stage, back);
        stage.plug_in(last, false);
        for ms in [2999, 3000] {
            let now = back + Duration::from_millis(ms);
            rebind_at(&stage, now);
            {
                let mut inner = stage.engine.inner.lock();
                composition_suspend_tick_at(&mut inner, now);
                let pending = inner.intent.pending.as_ref().map(|p| p.kind);
                assert_eq!(pending, (ms == 3000).then_some(TransitionKind::Resume));
            }
            assert_eq!(stage.camera_on_air(), Some(first));
            camera_pictures::arrives(Look::one(first)).await.unwrap();
        }
        run_pending(&stage.engine).await;
        stage.rests().await;
        stage.is_right().await.unwrap();
        assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
        stage.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_loss_on_resume_keeps_front_through_an_encoder_edit() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    for open in [1, 2] {
        let mut stage = layout_beside(3).await;
        let stream = stage.engine.inner.lock().current_stream().unwrap();
        stage.unplug(MAIN);
        stage.settle().await.unwrap();
        stage.plug_in(MAIN, false);
        stage.unplug_as_it_opens(SECOND, open);
        stage.half_a_minute().await;
        assert!(stage.dropped(SECOND));
        assert_eq!(stage.camera_on_air(), Some(MAIN));
        stage.is_right().await.unwrap();
        let proven = stage.engine.known_good_confirmed().unwrap();
        assert_eq!(proven.input_id.as_deref(), Some("front"));
        assert!(proven.composition.is_none());
        let next = Set {
            encoder: "auto",
            ..stage.set.clone()
        };
        stage.applies(encoder(), next).await.unwrap();
        stage.plug_in(SECOND, false);
        stage.settle().await.unwrap();
        assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
        stage.stop().await.unwrap();
    }
}

/// Front can only cover at a smaller size. It cannot block rear from replacing the spare.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_below_the_set_size_does_not_block_the_other_layout_camera() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = layout_beside(3).await;
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    stage.unplug(MAIN);
    stage.unplug(SECOND);
    stage.settle().await.unwrap();
    let start = Instant::now() + stage.ahead;
    *TOO_FAST.lock() = Some(HD);
    GONE.lock().retain(|id| id != "front");
    let mut rows = stage.rows();
    rows.push(device("front", "serial-A", &[SD]));
    *stage.engine.device_registry_guard() = registry_with_devices(rows);
    rebind_at(&stage, start);
    rebind_at(&stage, start + Duration::from_secs(4));
    assert_eq!(stage.camera_on_air(), Some(THIRD));
    assert!(stage.engine.inner.lock().cameras().stands_in("front"));
    GONE.lock().retain(|id| id != "rear");
    stage.cameras[SECOND].plugged = true;
    stage.expects();
    let mut rows = stage.rows();
    rows.push(device("front", "serial-A", &[SD]));
    *stage.engine.device_registry_guard() = registry_with_devices(rows);
    rebind_at(&stage, start + Duration::from_secs(5));
    for (ms, expected) in [(7999, THIRD), (8000, SECOND)] {
        let now = start + Duration::from_millis(ms);
        rebind_at(&stage, now);
        composition_suspend_tick_at(&mut stage.engine.inner.lock(), now);
        assert!(stage.engine.inner.lock().intent.pending.is_none());
        assert_eq!(stage.camera_on_air(), Some(expected));
        camera_pictures::arrives(Look::one(expected)).await.unwrap();
    }
    stage.unplug(MAIN);
    *TOO_FAST.lock() = None;
    stage.plug_in(MAIN, false);
    stage.settle().await.unwrap();
    assert_eq!(stage.engine.inner.lock().current_stream(), Some(stream));
    stage.stop().await.unwrap();
}
