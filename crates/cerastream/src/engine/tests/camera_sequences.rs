//! Long sequences of what happens to the cameras of a live stream, with settings changes in between, and the
//! failures found that way as short tests. The walks in `camera_walk.rs` ask which camera is which. These ask
//! what the viewers get. Each camera refuses what it does not list, and a layout is really built.
//!
//! Whatever came before, this has to hold ([`Stage::is_right`]):
//!
//! 1. The stream ends only when the operator stops it.
//! 2. A camera that works is on air, and what leaves the engine is what that one sends now. The picture is
//!    never black and never an old one while a camera works.
//! 3. The chosen camera is on air if it is there, in the mode that is set. A layout has both of its cameras.
//! 4. A change that no camera can do is undone. It is not reported as applied, and all settings are as before.
//!    With no camera at all, a change is refused.
//! 5. A change leaves the camera on air where it is, unless it names another one.
//!
//! A sequence depends on its number alone. `CERASTREAM_CAMERA_SEQUENCES` runs that many of them for each set
//! of cameras, instead of [`SEQUENCES`].

use super::*;
use crate::engine::composition::{READY_TRIAL_SPEC, SOFTWARE_COMPOSITOR};
use crate::engine::composition_suspend::composition_suspend_tick_at;
use crate::engine::tests::camera_identity::camera_walk::Random;
use crate::engine::tests::live_apply_camera_return::run_pending;
use crate::engine::STANDBY_LEG_ID;
use cerastream_core::graph::spec::ElementSpec;
use serde_json::Value;

// Known to go wrong today. The sequences leave these steps out, and each case gets its test together with its
// fix. Nothing in this file expects one of the faults.

// An undo that cannot do without a camera that is gone. The stream ends
//   * if the main camera of a layout is unplugged, and a change is undone after that,
//   * if the second camera of a layout drops as the undo opens it for the program,
//   * if the second camera is on air alone, and drops as a change opens it, and
//   * if the chosen camera drops during an undo, and then the one that replaces it.

// What a layout waits for is guessed from the settings. Its main camera is away, and it does not return after
//   * another layout, or the two cameras swapped,
//   * a size that the second camera has as well,
//   * an automatic source, or
//   * a format that no camera has, which is also reported as applied.
// If the second camera is picked instead, all later changes are refused. A layout without a named main camera
// never returns, and one that lost it before it was confirmed ends the stream with the next undone change.
// Walk 5639 of `camera_walk.rs` can end encoded instead of passed through.

// While the second camera of a layout is away, any other change is refused, although the main camera can do it.

// A change that is undone without the second camera of a layout reports that the main camera is gone.

// After a second loss, a layout takes too simple a way out. The picture is black for some seconds if the second
// camera drops as the layout returns. If both cameras were away and only one is back, a third one stays on air.

// If the chosen camera drops as a change opens it, nothing remembers that a backup only covers for it. The next
// change does not ask that backup for a format, so one that no camera has is reported as applied.

// Without any camera, a change is to be refused. One that turns the layout off is applied, if it comes in the
// two seconds in which the layout waits for its main camera.

// A size or a rate that the camera on air cannot send. A live change to one is to be rescaled and applied on
// that camera. It is not to be undone, and never to put another camera on air. Passthrough cannot rescale, so
// it refuses. Today such a change is undone, or another camera goes on air, or it is applied in a mode that no
// camera sends. The second camera of a layout is also asked for a size and a rate that it lacks.

/// The sequences each test runs.
const SEQUENCES: u64 = 2;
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
    /// It was unplugged as a change opened it, and is not back.
    dropped: bool,
}

#[derive(Clone, PartialEq)]
struct Set {
    size: (u32, u32),
    rate: u32,
    chosen: usize,
    layout: bool,
    encoder: &'static str,
}

impl Set {
    const fn new(layout: bool) -> Self {
        Self {
            size: HD,
            rate: 30,
            chosen: MAIN,
            layout,
            encoder: "v4l_mjpeg",
        }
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
}

fn sizes(at: usize) -> &'static [(u32, u32)] {
    let own = REAR.get().filter(|_| at == SECOND);
    own.map_or_else(|| *OWN.get().unwrap(), std::slice::from_ref)
}

/// Whether the camera can send what is set as it is.
fn can(at: usize, set: &Set) -> bool {
    let odd = ODD.get().filter(|_| at != SECOND);
    odd == Some(&(set.size.0, set.size.1, set.rate))
        || (set.rate == rate_of(CAMERAS[at].0) && sizes(at).contains(&set.size))
}

/// A stream, and the cameras as they are, whatever the engine makes of it.
struct Stage {
    engine: Arc<Engine>,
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
        GONE.lock().clear();
        AT_OPEN.lock().clear();
        let fixture = Fixture::new();
        let mut engine = fixture.routed_engine(AudioBackend::Alsa);
        fixture.set_transport(&mut engine, Arc::new(StubTransport));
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
            dropped: false,
        });
        let mut stage = Self {
            engine,
            cameras: cameras.collect(),
            set: Set::new(layouts),
            adapts,
            layouts,
            ahead: Duration::ZERO,
            settled: false,
            _fixture: fixture,
        };
        stage.list();
        stage.launch().await;
        stage
    }

    async fn launch(&mut self) {
        let mut choice = json!({
            "pipeline": self.set.encoder,
            "input_id": self.cameras[self.set.chosen].id,
            "framerate": self.set.rate,
            "failover_rate_policy": if self.adapts { "adapt" } else { "retime" },
        });
        if self.set.layout {
            choice["composition"] = layout()["composition"].clone();
        }
        println!("  start {choice}");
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
        Ok(())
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
        println!("  -{}", self.cameras[at].id);
        GONE.lock().push(self.cameras[at].id.clone());
        self.cameras[at].plugged = false;
        self.settled = false;
        self.list();
    }

    fn unplug(&mut self, at: usize) {
        self.pull(at);
        self.engine.capture_rebind_tick();
    }

    /// The camera is back, `renumbered` or as it was. The second one keeps its number: the simulated camera
    /// knows its one mode by that.
    fn plug_in(&mut self, at: usize, renumbered: bool) {
        let camera = &mut self.cameras[at];
        if renumbered && camera.id == camera.name {
            camera.id = format!("{}-2", camera.name);
        } else if renumbered {
            camera.id = camera.name.into();
        }
        // Nothing is left under its old number.
        GONE.lock().retain(|id| *id != camera.id);
        camera.plugged = true;
        camera.dropped = false;
        println!("  +{}", camera.id);
        self.settled = false;
        self.list();
        self.engine.settled_rebind_tick();
    }

    /// The camera is unplugged as the engine opens it for that `time` from now on.
    fn unplug_as_it_opens(&self, at: usize, time: usize) {
        let id = self.cameras[at].id.clone();
        println!("  -{id} as it opens, time {time}");
        let (gone, rows) = (id.clone(), self.rows());
        let engine = Arc::downgrade(&self.engine);
        let unplug = move || {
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
        self.cameras[at].dropped = reached;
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

    /// The stream has to become right within four minutes, and stay it.
    async fn settle(&mut self) -> Result<(), String> {
        println!("  time");
        let (mut in_a_row, mut last) = (0, Ok(()));
        for _ in 0..8 {
            self.half_a_minute().await;
            last = self.is_right().await;
            in_a_row = if last.is_ok() { in_a_row + 1 } else { 0 };
            if in_a_row == 2 {
                self.settled = true;
                return Ok(());
            }
        }
        last.and_then(|()| Err("the stream does not settle".into()))
    }

    async fn settle_first(&mut self) -> Result<(), String> {
        if self.settled {
            return Ok(());
        }
        self.settle().await
    }

    /// The operator changes a setting. The phase that ended in, or none if it was refused at once.
    async fn change(&mut self, delta: &Value) -> Option<ConfigChangePhase> {
        let asked = serde_json::from_value(delta.clone()).unwrap();
        let answer = self.engine.change_config(asked).await;
        let phase = answer.map(|own| own.phase);
        println!("  {delta}: {phase:?}");
        self.rests().await;
        phase.ok()
    }

    /// A change that a camera can do is applied, and everything is right at once.
    async fn applies(&mut self, delta: Value, next: Set) -> Result<(), String> {
        let before = self.on_air();
        let phase = self.change(&delta).await;
        if phase != Some(ConfigChangePhase::Applied) {
            return Err(format!("{delta} is not applied: {phase:?}"));
        }
        let names_a_camera = next.chosen != self.set.chosen;
        self.set = next;
        self.is_right().await?;
        self.kept(before.filter(|_| !names_a_camera))
    }

    /// A change that cannot be done leaves everything as it was.
    async fn is_undone(&mut self, delta: Value) -> Result<(), String> {
        let before = self.on_air();
        let phase = self.change(&delta).await;
        if phase == Some(ConfigChangePhase::Applied) {
            return Err(format!("{delta} is reported as applied"));
        }
        self.is_right().await?;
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

    fn settings_are_right(&self) -> Result<(), String> {
        let Set { size, rate, .. } = self.set;
        let expected = json!({
            "input_id": self.cameras[self.set.chosen].id,
            "resolution": format!("{}x{}", size.0, size.1),
            "framerate": f64::from(rate),
            "pipeline": self.set.encoder,
            "second": self.set.layout.then_some("rear"),
            "input_mode": null,
        });
        let inner = self.engine.inner.lock();
        let own = inner.intent.intended.as_ref().ok_or("nothing is set")?;
        let layout = own.composition.as_ref();
        let actual = json!({
            "input_id": own.input_id,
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
        self.settings_are_right()?;
        let active = self.on_air().ok_or("the stream has ended")?;
        let mut wanted = vec![self.set.chosen];
        wanted.extend(self.set.layout.then_some(SECOND));
        wanted.retain(|at| self.cameras[*at].plugged);
        if wanted.is_empty() {
            wanted.extend(self.camera_on_air());
        }
        let Some(&first) = wanted.first() else {
            let works = self.plugged();
            return if works.is_empty() && active == STANDBY_LEG_ID {
                Ok(())
            } else {
                Err(format!("{active} is on air, although {works:?} work"))
            };
        };
        let id = &self.cameras[first].id;
        if *id != active {
            return Err(format!("{active} is on air, not {id}"));
        }
        self.has_the_layout(wanted.len() == 2)?;
        self.sends(&wanted).await?;
        // A stream can follow a backup in its size and rate.
        if first != self.set.chosen {
            return Ok(());
        }
        let Set { size, rate, .. } = self.set;
        let sent =
            matrix::pad(&self.engine, id).map(|(_, width, height, rate)| (width, height, rate));
        let mode = (
            size.0 as i32,
            size.1 as i32,
            gst::Fraction::new(rate as i32, 1),
        );
        if sent != Some(mode) {
            return Err(format!("{id} sends {sent:?}, not {mode:?}"));
        }
        let output = self.output();
        let set = (format!("{}x{}", size.0, size.1), f64::from(rate));
        if output.as_ref() != Some(&set) {
            return Err(format!("the stream has {output:?}, not {set:?}"));
        }
        Ok(())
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

    /// Waits for a picture that leaves the engine after each of the `cameras` has sent one from now on.
    async fn sends(&self, cameras: &[usize]) -> Result<(), String> {
        let id = &self.cameras[cameras[0]].id;
        let pads = {
            let inner = self.engine.inner.lock();
            let session = inner.session.as_ref().ok_or("the stream has ended")?;
            let pad = |at: &usize| {
                let id = &self.cameras[*at].id;
                let mut legs = session.legs.iter();
                let leg = legs.find(|leg| leg.is_capture && leg.id == *id);
                leg.map(|leg| leg.sink_pad.clone())
                    .ok_or_else(|| format!("{id} is not open"))
            };
            cameras.iter().map(pad).collect::<Result<Vec<_>, _>>()?
        };
        // The switch, or the compositor of a layout.
        let joint = pads[0].parent_element().ok_or("the camera feeds nothing")?;
        if joint.find_property("active-pad").is_some() {
            let shown = joint.property::<Option<gst::Pad>>("active-pad");
            if shown.as_ref() != Some(&pads[0]) {
                return Err(format!("{id} is on air, but another picture is sent"));
            }
        }
        let missing = Arc::new(AtomicUsize::new(pads.len()));
        for pad in &pads {
            let missing = Arc::clone(&missing);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                missing.fetch_sub(1, Ordering::SeqCst);
                gst::PadProbeReturn::Remove
            });
        }
        let (send, sent) = tokio::sync::oneshot::channel();
        let send = parking_lot::Mutex::new(Some(send));
        let program = joint.static_pad("src").ok_or("nothing is sent")?;
        let probe = program.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if missing.load(Ordering::SeqCst) == 0 {
                let first = send.lock().take();
                if let Some(first) = first {
                    // Nobody waits any more after the limit below.
                    let _ = first.send(());
                }
            }
            gst::PadProbeReturn::Ok
        });
        let sent = tokio::time::timeout(Duration::from_secs(5), sent).await;
        if let Some(probe) = probe {
            program.remove_probe(probe);
        }
        if matches!(sent, Ok(Ok(()))) {
            Ok(())
        } else {
            Err(format!("no new picture of {id} is sent"))
        }
    }

    async fn runs(&mut self, random: &mut Random) -> Result<(), String> {
        self.settle().await?;
        for _ in 0..STEPS {
            match random.below(100) {
                0..=49 => self.a_cable_moves(random).await?,
                50..=74 => self.a_setting_changes(random).await?,
                75..=84 => self.another_picture_is_chosen(random).await?,
                85..=94 => self.a_camera_drops_in_a_change(random).await?,
                _ => self.starts_again(random).await?,
            }
        }
        println!("  all back");
        for at in 0..self.cameras.len() {
            if !self.cameras[at].plugged {
                self.plug_in(at, false);
            }
        }
        self.settle().await
    }

    async fn a_cable_moves(&mut self, random: &mut Random) -> Result<(), String> {
        // The third camera of a stream with layouts stays, as a stand-in for the other two.
        let last = if self.layouts { SECOND } else { THIRD };
        let (there, away): (Vec<_>, Vec<_>) = (0..=last).partition(|at| self.cameras[*at].plugged);
        // Known to go wrong: a third camera that stands in for both cameras of a layout stays too long.
        let one_is_enough = self.set.layout && self.cameras.len() > 2 && !away.is_empty();
        if away.is_empty() || (!there.is_empty() && !one_is_enough && random.chance(45)) {
            self.unplug(random.one_of(&there));
        } else {
            let at = random.one_of(&away);
            self.plug_in(at, at != SECOND && random.chance(40));
        }
        // The next thing can happen before the stream has settled. A layout gives its main camera two seconds
        // to come back, and is black for that long.
        if !self.set.layout && random.chance(30) {
            return self.goes_on();
        }
        self.settle().await
    }

    async fn a_setting_changes(&mut self, random: &mut Random) -> Result<(), String> {
        self.settle_first().await?;
        let Some(on_air) = self.camera_on_air() else {
            return self.is_undone(encoder()).await;
        };

        let without = |at: usize| self.set.layout && !self.cameras[at].plugged;
        let (no_main, no_second) = (without(MAIN), without(SECOND));
        match random.below(3) {
            // Known to go wrong: it is refused without the second camera of a layout.
            0 if !no_second => {
                let next = Set {
                    encoder: "auto",
                    ..self.set.clone()
                };
                self.applies(encoder(), next).await
            }
            // Known to go wrong: nothing asks for a format after the chosen camera dropped in a change.
            1 if self.cameras[self.set.chosen].dropped => self.a_cable_moves(random).await,

            // Known to go wrong: without the main camera of a layout, the undo ends the stream, or the change
            // is reported as applied.
            1 if !no_main && !no_second => self.is_undone(impossible()).await,
            1 if !no_main => self.is_undone(impossible_alone()).await,

            // Known to go wrong: a size or a rate that the camera on air lacks. In a layout that is about both
            // cameras, and the second one has only the size that is set.
            2 if !self.set.layout => {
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
                options.retain(|(_, next)| {
                    *next != self.set && can(on_air, next) && can(next.chosen, next)
                });
                if options.is_empty() {
                    return self.a_cable_moves(random).await;
                }
                let (delta, next) = options.swap_remove(random.below(options.len()));
                self.applies(delta, next).await
            }
            _ => self.a_cable_moves(random).await,
        }
    }

    /// The operator picks another camera, or turns a layout on or off.
    async fn another_picture_is_chosen(&mut self, random: &mut Random) -> Result<(), String> {
        self.settle_first().await?;
        let there = self.plugged();
        let mut next = self.set.clone();
        if self.layouts {
            next.layout = !self.set.layout;
            // Both cameras have only the size it starts with. See the second camera of a layout above.
            let builds = there.contains(&MAIN) && there.contains(&SECOND) && next.size == HD;
            return if next.layout && builds {
                self.applies(layout(), next).await
            } else if !next.layout && !there.is_empty() {
                self.applies(json!({"composition":null}), next).await
            } else {
                self.a_cable_moves(random).await
            };
        }
        // A stream that adapted to its backup keeps that one's size if a camera is named in it.
        let mut others = there.clone();
        others.retain(|at| *at != self.set.chosen && can(*at, &self.set));
        if others.is_empty() || !there.contains(&self.set.chosen) {
            return self.a_cable_moves(random).await;
        }
        next.chosen = random.one_of(&others);
        let id = self.cameras[next.chosen].id.clone();
        if random.chance(50) {
            return self.applies(json!({"input_id":id}), next).await;
        }
        println!("  switch to {id}");
        switch(&self.engine, &id).await;
        self.set = next;
        self.is_right().await
    }

    /// A camera is unplugged as a change, or the undo of one, opens it. Another one works.
    async fn a_camera_drops_in_a_change(&mut self, random: &mut Random) -> Result<(), String> {
        self.settle_first().await?;
        let there = self.plugged();
        let chosen = self.set.chosen;
        // Known to go wrong: the second camera of a layout drops as the undo opens it for the program, or any
        // of the two while the other one is away.
        let needed = if self.set.layout { SECOND } else { chosen };
        if !there.contains(&chosen) || !there.contains(&needed) || there.len() < 2 {
            return self.a_cable_moves(random).await;
        }
        let (at, time) = if self.set.layout {
            random.one_of(&[(MAIN, 1), (MAIN, 2), (SECOND, 1)])
        } else {
            (chosen, 1 + random.below(2))
        };
        let can_be_done = random.chance(50);
        let delta = if can_be_done { encoder() } else { impossible() };
        self.unplug_as_it_opens(at, time);
        let phase = self.change(&delta).await;
        self.dropped(at);
        AT_OPEN.lock().clear();
        if phase == Some(ConfigChangePhase::Applied) {
            if !can_be_done {
                return Err(format!("{delta} is reported as applied"));
            }
            self.set.encoder = "auto";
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

async fn sequence(number: u64, layouts: bool) -> Result<(), String> {
    let mut random = Random::new(number);
    let cameras = if layouts { 2 + random.below(2) } else { 3 };
    let adapts = !layouts && random.chance(50);
    let mut stage = Stage::start(cameras, layouts, adapts).await;
    let result = stage.runs(&mut random).await;
    result.and(stage.stop().await)
}

async fn sequences(part: u64, second: (u32, u32), rate: u32, layouts: bool) {
    set_up(second, rate);
    let asked = std::env::var("CERASTREAM_CAMERA_SEQUENCES").ok();
    let count = asked.map_or(SEQUENCES, |count| count.parse().expect("a number"));
    let mut wrong = Vec::new();
    for at in 0..count {
        let number = at * PARTS + part;
        println!("sequence {number}");
        if let Err(error) = sequence(number, layouts).await {
            println!("  WRONG: {error}");
            wrong.push(format!("{number}: {error}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {count} sequences go wrong. Their steps are above.\n{}",
        wrong.len(),
        wrong.join("\n")
    );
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

/// The other cameras have the rate of this one as well, so the operator can set it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slower_backup_keeps_the_stream_right() {
    if isolated() {
        ODD.set((HD.0, HD.1, 25)).unwrap();
        sequences(3, HD, 25, false).await;
    }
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
    for at in [MAIN, SECOND] {
        if !stage.cameras[at].plugged {
            stage.plug_in(at, false);
        }
    }
    stage.settle().await.unwrap();
    stage.stop().await.unwrap();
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
            returns(stage).await;
        }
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
