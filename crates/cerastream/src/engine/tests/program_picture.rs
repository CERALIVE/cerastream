use super::*;
use crate::engine::capture::realize_capture_leg;
use crate::engine::capture_rebind::bus_error::name_capture_leg_elements;
use crate::engine::mic_routes::tests::Fixture;
use cerastream_core::graph::ElementSpec;
use cerastream_core::preview::PreviewEvent;
use parking_lot::Mutex;
use std::io::Write;
use std::process::{Command, Stdio};

#[path = "program_map.rs"]
pub(in crate::engine) mod first_map;
#[path = "program_offscreen.rs"]
mod offscreen;
#[path = "program_outcomes.rs"]
mod outcomes;
#[path = "program_presets.rs"]
mod presets;
#[path = "program_warming.rs"]
mod warming;

#[derive(Default)]
struct Film {
    pipeline: gst::glib::WeakRef<gst::Pipeline>,
    source: Mutex<Option<gst::glib::WeakRef<gst::Element>>>,
    front: AtomicBool,
    early: AtomicBool,
    held: Notify,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    program: Mutex<Vec<u8>>,
    tee: Mutex<Vec<u8>>,
    preview: AtomicUsize,
    annex_b: Mutex<Vec<u8>>,
    audio: AtomicUsize,
    groups: AtomicUsize,
    mux_video: AtomicUsize,
    encoded: Mutex<Option<(i32, i32, gst::Fraction)>>,
    filters: Mutex<Vec<gst::glib::WeakRef<gst::Element>>>,
    bytes: Mutex<Vec<u8>>,
    native: Mutex<Vec<u8>>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Scene {
    #[default]
    Rear,
    One,
    NoVideo,
    AudioFirst,
    NoRear,
    Cold,
    Absent,
    Open,
}

#[derive(Default)]
struct Recorder {
    films: Mutex<Vec<Arc<Film>>>,
    scene: Mutex<Scene>,
    disconnected: AtomicBool,
    resumed: AtomicUsize,
    /// Refuse the next connection. The engine only makes one if the open one is down, so it is
    /// down from then on until a connection succeeds.
    reject: AtomicBool,
    down: AtomicBool,
    full_size: AtomicBool,
    sent: Notify,
    waiting: Notify,
    group: Notify,
    hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Transport for Recorder {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        let refused = self.reject.swap(false, Ordering::SeqCst);
        self.down.store(refused, Ordering::SeqCst);
        if refused {
            return Err(TransportError::Connect(-1));
        }
        if self.disconnected.swap(false, Ordering::SeqCst) {
            self.resumed
                .store(self.last().bytes.lock().len(), Ordering::Release);
        }
        Ok(())
    }

    /// Every new graph sets its pace before it plays, also on the connection it goes on with.
    fn set_input_rate_floor(&self, _: u32) {
        let film = self.last();
        let playing = film
            .pipeline
            .upgrade()
            .is_none_or(|pipeline| pipeline.current_state() == gst::State::Playing);
        if self.full_size.load(Ordering::SeqCst) && !playing {
            for filter in film.filters.lock().iter() {
                fit_to_program(&filter.upgrade().unwrap());
            }
        }
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        if self.disconnected.load(Ordering::Acquire) {
            return Err(TransportError::NotConnected);
        }
        let film = self.last();
        let held = self.hold.lock().take();
        if let Some(release) = held {
            self.waiting.notify_one();
            release.recv_timeout(Duration::from_secs(8)).unwrap();
        }
        film.bytes.lock().extend_from_slice(payload);
        self.sent.notify_one();
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        if self.reject.load(Ordering::SeqCst) || self.down.load(Ordering::SeqCst) {
            return Err(TransportError::NotConnected);
        }
        Ok(TransportStats::default())
    }
    fn stop(&self) {}
}

// Match the size the builder actually asked of its standby branch, never a test expectation.
fn fit_to_program(filter: &gst::Element) {
    let pipeline = filter
        .parent()
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let standby = pipeline
        .children()
        .into_iter()
        .find(|element| {
            element.factory().is_some_and(|f| f.name() == "capsfilter")
                && !element.name().starts_with("capleg:")
                && element
                    .property::<gst::Caps>("caps")
                    .structure(0)
                    .is_some_and(|s| s.name() == "video/x-raw")
        })
        .unwrap();
    filter.set_property("caps", standby.property::<gst::Caps>("caps"));
}

impl Recorder {
    fn last(&self) -> Arc<Film> {
        self.films.lock().last().unwrap().clone()
    }

    async fn until(&self, mut condition: impl FnMut() -> bool) {
        timeout(Duration::from_secs(8), async {
            while !condition() {
                self.sent.notified().await;
            }
        })
        .await
        .expect("no program progress");
    }

    async fn confirm(&self, engine: &Engine) {
        self.until(|| {
            engine.known_good_tick();
            engine.known_good_confirmed().is_some()
        })
        .await;
    }
}

fn observe(pad: &gst::Pad, record: impl Fn(u8) + Send + Sync + 'static) {
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let raw = info.buffer().unwrap().map_readable().unwrap();
        record(raw[0]);
        gst::PadProbeReturn::Ok
    })
    .unwrap();
}

fn watch(pipeline: &gst::Pipeline, switch: &gst::Element, film: &Arc<Film>, preview: bool) {
    // The test camera builder runs before the program guard is installed.
    let clock = film.clone();
    switch
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let release = clock.release.lock().take();
            if let Some(wait) = release {
                clock.held.notify_one();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    let state = pipeline.downgrade();
    let signal = film.clone();
    switch.connect_notify(Some("active-pad"), move |switch, _| {
        if !signal.front.load(Ordering::Acquire)
            && switch.current_state() == gst::State::Paused
            && state
                .upgrade()
                .is_some_and(|p| p.current_state() == gst::State::Ready)
            && switch
                .property::<Option<gst::Pad>>("active-pad")
                .and_then(|p| p.peer())
                .and_then(|p| p.parent_element())
                .is_some_and(|e| e.name().starts_with("capleg:rear:"))
        {
            signal.early.store(true, Ordering::Release);
        }
    });
    let input = switch.static_pad("src").unwrap().peer().unwrap();
    let out = film.clone();
    observe(&input, move |y| out.program.lock().push(y));
    if preview {
        let tee = pipeline.by_name("preview_tee").unwrap();
        let out = film.clone();
        observe(&tee.static_pad("sink").unwrap(), move |y| {
            out.tee.lock().push(y)
        });
        let sink = pipeline.by_name("preview_sink").unwrap();
        let out = film.clone();
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let bytes = info.buffer().unwrap().map_readable().unwrap();
                out.annex_b.lock().extend_from_slice(bytes.as_slice());
                out.preview.fetch_add(1, Ordering::SeqCst);
                gst::PadProbeReturn::Ok
            })
            .unwrap();
    }
    let audio = film.clone();
    pipeline
        .by_name("mux")
        .unwrap()
        .connect_pad_added(move |_, pad| {
            let audio = audio.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if pad
                    .current_caps()
                    .is_some_and(|c| c.structure(0).unwrap().name() == "audio/mpeg")
                    && info.buffer().unwrap().size() > 0
                {
                    if preview
                        && !audio.early.load(Ordering::Acquire)
                        && audio.program.lock().is_empty()
                    {
                        return gst::PadProbeReturn::Drop;
                    }
                    audio.audio.fetch_add(1, Ordering::SeqCst);
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        });
}

fn camera(id: &str) -> DiscoveredDevice {
    let entries = [(1280, 720), (1920, 1080)]
        .into_iter()
        .flat_map(|(w, h)| {
            ["30/1", "25/1"].map(|fps| CapsEntry::new("image/jpeg").dims(w, h).framerate(fps))
        })
        .collect::<Vec<_>>();
    DiscoveredDevice::video(id, id)
        .with_caps(CapsSummary::from_entries(&entries))
        .with_caps_entries(entries)
}

fn setup_cameras(fixture: &Fixture, ids: &[&str], preview: bool) -> (Arc<Engine>, Arc<Recorder>) {
    gst::init().unwrap();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    let recorder = Arc::new(Recorder::default());
    fixture.set_transport(&mut engine, recorder.clone());
    *engine.device_registry_guard() =
        registry_with_devices(ids.iter().map(|id| camera(id)).collect());
    let director = recorder.clone();
    let control = engine.preview_leg_control();
    let previous = gst::glib::WeakRef::<gst::Pipeline>::new();
    let previous = Mutex::new(previous);
    engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
        if previous.lock().upgrade().as_ref() != Some(pipeline) {
            previous.lock().set(Some(pipeline));
            let film = Arc::new(Film {
                pipeline: pipeline.downgrade(),
                ..Default::default()
            });
            watch(pipeline, switch, &film, preview);
            let mux = pipeline.by_name("mux").unwrap();
            let video = mux.sink_pads()[0].peer().unwrap();
            let gate = director.clone();
            let track = film.clone();
            video
                .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                    if *gate.scene.lock() == Scene::AudioFirst {
                        let buffer = info.buffer().unwrap();
                        if let Some(pts) = buffer.pts() {
                            pad.push_event(gst::event::Gap::new(pts, buffer.duration()));
                        }
                        return gst::PadProbeReturn::Drop;
                    }
                    let caps = pad.current_caps().unwrap();
                    let s = caps.structure(0).unwrap();
                    *track.encoded.lock() = Some((
                        s.get("width").unwrap(),
                        s.get("height").unwrap(),
                        s.get("framerate").unwrap(),
                    ));
                    track.mux_video.fetch_add(1, Ordering::SeqCst);
                    gst::PadProbeReturn::Ok
                })
                .unwrap();
            let track = film.clone();
            let listener = director.clone();
            pipeline
                .by_name("appsink")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(
                    gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                    move |_, _| {
                        track.groups.fetch_add(1, Ordering::SeqCst);
                        listener.group.notify_one();
                        gst::PadProbeReturn::Ok
                    },
                )
                .unwrap();
            director.films.lock().push(film);
            if preview {
                control.activate(None);
            }
        }
        let scene = *director.scene.lock();
        if scene == Scene::Absent {
            return Ok(None);
        }
        let film = director.last();
        let front = id == "front";
        let third = id == "third";
        let pattern = if scene == Scene::One {
            "snow"
        } else if front {
            "red"
        } else if third {
            "blue"
        } else {
            "white"
        };
        let mut spec = GraphSpec::new();
        for item in [
            ElementSpec::new("videotestsrc")
                .prop("is-live", "true")
                .prop("pattern", pattern),
            ElementSpec::caps("video/x-raw,format=I420,width=320,height=180,framerate=30/1"),
            ElementSpec::new("queue"),
        ] {
            let n = spec.push(item);
            if n > 0 {
                spec.link(n - 1, n);
            }
        }
        name_capture_leg_elements(&mut spec, id);
        let leg = realize_capture_leg(pipeline, switch, &spec, index)?;
        if id == "rear" {
            *film.source.lock() = Some(leg.elements[2].downgrade());
        }
        if pipeline.current_state() == gst::State::Playing
            && director.full_size.load(Ordering::SeqCst)
        {
            fit_to_program(&leg.elements[1]);
        }
        film.filters.lock().push(leg.elements[1].downgrade());
        let silent = director.clone();
        leg.elements[2]
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let scene = *silent.scene.lock();
                if scene == Scene::NoVideo
                    || (scene == Scene::NoRear && !front)
                    || (scene == Scene::Cold && !third)
                {
                    return gst::PadProbeReturn::Drop;
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        let audit = film;
        let seen = AtomicUsize::new(0);
        let schedule = director.clone();
        leg.sink_pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                if front && n == 0 {
                    audit.front.store(true, Ordering::SeqCst);
                }
                let scene = *schedule.scene.lock();
                let hold = match scene {
                    Scene::Rear => {
                        !front
                            && !(audit.front.load(Ordering::SeqCst)
                                && (audit.early.load(Ordering::SeqCst)
                                    || !audit.program.lock().is_empty()))
                    }
                    Scene::One => n > 0,
                    Scene::NoRear => !front,
                    Scene::Cold => !third,
                    Scene::NoVideo => true,
                    Scene::Open | Scene::Absent | Scene::AudioFirst => false,
                };
                if hold {
                    return gst::PadProbeReturn::Drop;
                }
                let mut data = info
                    .buffer_mut()
                    .unwrap()
                    .make_mut()
                    .map_writable()
                    .unwrap();
                data[4..12].copy_from_slice(&n.to_be_bytes());
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        Ok(Some(leg))
    }));
    (Arc::new(engine), recorder)
}

fn params(sound: &str) -> StartParams {
    serde_json::from_value(json!({
        "pipeline":"v4l_mjpeg","codec":"h264","input_id":"rear","resolution":"1280x720",
        "framerate":30,"audio":{"mode":sound},"video_passthrough":"off",
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
    }))
    .unwrap()
}

fn decoded_luma(stream: &[u8], format: &str) -> Vec<u8> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-threads",
            "1",
            "-f",
            format,
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-filter_threads",
            "1",
            "-vf",
            "scale=1:1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stream).unwrap();
    let decoded = child.wait_with_output().unwrap();
    assert!(decoded.status.success());
    assert!(!decoded.stdout.is_empty());
    decoded.stdout
}

async fn prefix(scoped: bool, change: bool, rollback: bool) {
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["front", "rear"], true);
    let (publisher, mut viewer) = tokio::sync::broadcast::channel(128);
    engine.set_preview_publisher(publisher);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    if scoped {
        let mut request = serde_json::to_value(params("default")).unwrap();
        request["attempt_id"] = peer.prepare().await;
        let reply = peer.call("start", request).await;
        assert!(reply["result"]["session_id"].is_string(), "{reply}");
    } else {
        engine.start(params("none")).await.unwrap();
    }
    record.confirm(&engine).await;
    if change {
        record.reject.store(rollback, Ordering::SeqCst);
        let reply = engine
            .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
            .await
            .unwrap();
        let phase = if rollback { "reverted" } else { "applied" };
        assert_eq!(serde_json::to_value(reply.phase).unwrap(), phase);
    }
    let film = record.last();
    record
        .until(|| film.preview.load(Ordering::SeqCst) >= 2 && film.program.lock().len() >= 4)
        .await;
    let valve = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .by_name("preview_valve")
        .unwrap();
    assert!(!valve.property::<bool>("drop"));
    timeout(Duration::from_secs(3), async {
        while !matches!(viewer.recv().await.unwrap(), PreviewEvent::Au(_)) {}
    })
    .await
    .unwrap();
    engine.stop(None).await.unwrap();
    let decoded = decoded_luma(&film.bytes.lock(), "mpegts");
    let preview = decoded_luma(&film.annex_b.lock(), "h264");
    let admitted = film.program.lock();
    let tee = film.tee.lock();
    assert!(!tee.is_empty());
    assert!(
        admitted.iter().chain(tee.iter()).all(|&y| y > 200)
            && decoded.iter().chain(preview.iter()).all(|&y| y > 200),
        "rear only: admitted {admitted:?}, tee {tee:?}, decoded {decoded:?}, preview {preview:?}"
    );
    assert!(film.early.load(Ordering::Acquire));
    if scoped {
        assert!(film.audio.load(Ordering::Acquire) > 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_camera_listing_never_sends_a_front_picture() {
    use crate::engine::tests::camera_identity::{bench, in_own_process, A};
    if !in_own_process(
        module_path!(),
        "late_camera_listing_never_sends_a_front_picture",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let attachment = bench(fixture.root()).usb_attachment;
    let (engine, record) = setup_cameras(&fixture, &["front"], false);
    *record.scene.lock() = Scene::Open;
    let (send, waiting) = tokio::sync::oneshot::channel();
    *engine.listing_wait.lock() = Some(send);
    let mut request = params("none");
    request.input_id = Some(A.into());
    let start = engine.start(request);
    tokio::pin!(start);
    tokio::select! {
        reply = &mut start => panic!("Start finished before discovery: {reply:?}"),
        id = waiting => assert!(id.unwrap().is_none()),
    }
    assert!(record.films.lock().is_empty());
    let mut pick = camera(A);
    pick.usb_attachment = attachment;
    *engine.device_registry_guard() = registry_with_devices(vec![camera("front"), pick]);
    start.await.unwrap();
    let film = record.last();
    record
        .until(|| film.front.load(Ordering::Acquire) && film.program.lock().len() >= 4)
        .await;
    engine.stop(None).await.unwrap();
    let decoded = decoded_luma(&film.bytes.lock(), "mpegts");
    assert!(
        film.program.lock().iter().chain(&decoded).all(|&y| y > 200),
        "{decoded:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_mjpeg_pick_replaced_before_build_never_reaches_the_node() {
    use crate::engine::tests::camera_identity::{bench, in_own_process, replace_a_by_twin, A};
    if !in_own_process(
        module_path!(),
        "a_late_mjpeg_pick_replaced_before_build_never_reaches_the_node",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let mut pick = camera(A);
    pick.usb_attachment = bench(fixture.root()).usb_attachment;
    let (engine, record) = setup_cameras(&fixture, &["front"], false);
    *record.scene.lock() = Scene::Open;
    let (send, waiting) = tokio::sync::oneshot::channel();
    *engine.listing_wait.lock() = Some(send);
    let (entered, handoff) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.start_meter_barrier.lock() = Some((entered, held));
    let mut request = params("none");
    request.input_id = Some(A.into());
    let launch = engine.clone();
    let start = tokio::spawn(async move { launch.start(request).await });
    timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap();
    *engine.device_registry_guard() = registry_with_devices(vec![camera("front"), pick.clone()]);
    timeout(Duration::from_secs(1), handoff)
        .await
        .unwrap()
        .unwrap();
    replace_a_by_twin();
    let twin =
        cerastream_core::sources::usb_attachment::UsbAttachment::for_node(fixture.root(), &pick);
    assert!(twin.is_some() && twin != pick.usb_attachment);
    pick.usb_attachment = twin;
    *engine.device_registry_guard() = registry_with_devices(vec![camera("front"), pick]);
    resume.send(()).unwrap();
    let result = start.await.unwrap();
    if result.is_ok() {
        engine.stop(None).await.unwrap();
    }
    assert!(
        record.films.lock().is_empty(),
        "built a graph for a reused node: {result:?}"
    );
    assert!(matches!(
        result,
        Err(EngineError::CaptureUnavailable { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_start_has_no_front_prefix() {
    prefix(false, false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attempt_start_has_no_front_prefix() {
    prefix(true, false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applied_camera_has_no_front_prefix() {
    prefix(false, true, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rolled_back_camera_has_no_front_prefix() {
    prefix(false, true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_sent_groups_from_one_image_do_not_confirm_settings() {
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["rear"], false);
    *record.scene.lock() = Scene::One;
    engine.start(params("none")).await.unwrap();
    record
        .until(|| {
            engine
                .inner
                .lock()
                .session
                .as_ref()
                .unwrap()
                .liveness
                .count()
                >= 2
        })
        .await;
    engine.known_good_tick();
    let early = engine.known_good_confirmed();
    assert_eq!(record.last().program.lock().len(), 1);
    *record.scene.lock() = Scene::Open;
    record.confirm(&engine).await;
    engine.stop(None).await.unwrap();
    assert!(
        early.is_none(),
        "one image was promoted after multiple sends"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoded_audio_alone_cannot_launch_or_confirm_video() {
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["rear"], false);
    *record.scene.lock() = Scene::AudioFirst;
    let worker = engine.clone();
    let start = tokio::spawn(async move { worker.start(params("default")).await });
    timeout(Duration::from_secs(4), async {
        loop {
            record.group.notified().await;
            if record.last().groups.load(Ordering::SeqCst) >= 6 {
                break;
            }
        }
    })
    .await
    .expect("mux must produce AAC groups without any video");
    let film = record.last();
    let early = start.is_finished();
    engine.known_good_tick();
    let promoted = engine.known_good_confirmed();
    assert!(film.audio.load(Ordering::SeqCst) > 0);
    assert_eq!(film.mux_video.load(Ordering::SeqCst), 0);
    *record.scene.lock() = Scene::Open;
    start.await.unwrap().unwrap();
    record.confirm(&engine).await;
    engine.stop(None).await.unwrap();
    assert!(
        !early && promoted.is_none(),
        "AAC-only launch={early} promoted={}",
        promoted.is_some()
    );
}

fn current(engine: &Engine) -> (String, StartParams, StartParams) {
    let inner = engine.inner.lock();
    (
        inner.session.as_ref().unwrap().active.clone(),
        inner.current_params.clone().unwrap(),
        inner.intent.intended.clone().unwrap(),
    )
}

fn rejoin_details(engine: &Engine) -> String {
    let inner = engine.inner.lock();
    let s = inner.session.as_ref().unwrap();
    let ctx = s.rebind.as_ref().unwrap();
    format!(
        "pending={} degraded={:?} causes={:?} lanes={:?} legs={:?}",
        s.picture.removals.holds("rear"),
        s.cameras.lost(),
        ctx.capture_causes,
        ctx.lanes,
        s.legs.iter().map(|l| &l.id).collect::<Vec<_>>()
    )
}

async fn retry_trial(backup: bool, shape: bool) {
    use cerastream_ipc::messages::{ChangeReceipt, ConfigChangePhase, PictureShape};
    let fixture = Fixture::new();
    let ids: &[&str] = if backup {
        &["front", "rear"]
    } else {
        &["rear"]
    };
    let (engine, record) = setup_cameras(&fixture, ids, false);
    record.full_size.store(true, Ordering::SeqCst);
    *record.scene.lock() = Scene::Open;
    let bus = EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    let mut first = params("none");
    first.picture_shape = shape.then_some(PictureShape::Widescreen);
    engine.start(first).await.unwrap();
    record.confirm(&engine).await;
    let stream = engine.inner.lock().current_stream().unwrap().0;
    let good = engine.known_good_confirmed().unwrap();
    let lock = shape.then(|| "1280x720".to_string());
    assert_eq!(good.locked_size, lock);
    *record.scene.lock() = if backup {
        Scene::NoRear
    } else {
        Scene::NoVideo
    };
    let reply = engine
        .change_config(
            serde_json::from_value(json!({
                "resolution":"1920x1080","attempt_id":"trial","stream_id":stream,"receipt":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let reason = Some("picture_unconfirmed_live".to_string());
    assert_eq!(
        (reply.phase, reply.state, reply.reason, reply.locked_size),
        (
            ConfigChangePhase::RollbackFailed,
            StreamState::Streaming,
            reason.clone(),
            None
        )
    );
    let receipt = engine
        .inner
        .lock()
        .stop_ledger
        .change
        .receipts
        .lookup(&stream, "trial");
    assert_eq!(
        receipt,
        ChangeReceipt::Settled {
            phase: reply.phase,
            reason: reason.clone(),
            locked_size: None
        }
    );
    let mut phases = Vec::new();
    while !events.is_empty() {
        if let Event::ConfigChange { phase, reason, .. } = &events.try_recv().unwrap().params {
            phases.push((*phase, reason.clone()));
        }
    }
    assert_eq!(
        phases,
        [(ConfigChangePhase::Applying, None), (reply.phase, reason)]
    );
    let trial = record.last();
    assert_eq!(record.films.lock().len(), 2);
    let sent = trial.bytes.lock().len();
    record.until(|| trial.bytes.lock().len() > sent).await;
    assert_eq!(current(&engine).0, if backup { "front" } else { "standby" });
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().cameras.lost(),
        ["rear"]
    );
    let live = if backup { "front" } else { "rear" };
    *record.scene.lock() = Scene::Open;
    if backup {
        *engine.device_registry_guard() = registry_with_devices(vec![camera("front")]);
    } else {
        engine.settled_rebind_tick();
        record
            .until(|| trial.program.lock().last().is_some_and(|&y| y > 200))
            .await;
    }
    assert_eq!(current(&engine).0, live);
    assert_eq!(
        *trial.encoded.lock(),
        Some((1920, 1080, gst::Fraction::new(30, 1)))
    );
    engine.known_good_tick();
    assert_eq!(engine.known_good_confirmed(), Some(good.clone()));
    assert_eq!(current(&engine).2.resolution, good.resolution);
    check_retry(&engine, &record, live, &lock).await;
    if backup {
        *engine.device_registry_guard() =
            registry_with_devices(vec![camera("front"), camera("rear")]);
        engine.capture_rebind_tick();
        {
            let mut inner = engine.inner.lock();
            let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
            let due = ctx.committed_at["rear"] + Duration::from_secs(3);
            ctx.test_clock = Some(Arc::new(move || due));
        }
        engine.capture_rebind_tick();
        assert_eq!(current(&engine).0, "rear");
    }
    engine.stop(None).await.unwrap();
}

async fn check_retry(engine: &Engine, record: &Recorder, live: &str, lock: &Option<String>) {
    use cerastream_ipc::messages::ConfigChangePhase;
    for (fps, phase) in [
        (25, ConfigChangePhase::Applied),
        (30, ConfigChangePhase::Reverted),
    ] {
        record.reject.store(fps == 30, Ordering::SeqCst);
        let reply = engine
            .change_config(serde_json::from_value(json!({"framerate":fps})).unwrap())
            .await
            .unwrap();
        assert_eq!(reply.phase, phase, "{reply:?}");
        assert_eq!(&reply.locked_size, lock);
        let (active, real, accepted) = current(engine);
        assert_eq!(active, live);
        assert_eq!(accepted.input_id.as_deref(), Some("rear"));
        let confirmed = engine.known_good_confirmed().unwrap();
        assert_eq!(confirmed.input_id.as_deref(), Some(live));
        for settings in [real, accepted, confirmed] {
            assert_eq!(settings.resolution.as_deref(), Some("1280x720"));
            assert_eq!(settings.framerate, Some(25.0));
            assert_eq!(&settings.locked_size, lock);
        }
        assert_eq!(
            *record.last().encoded.lock(),
            Some((1280, 720, gst::Fraction::new(25, 1)))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsaved_tier_cannot_be_adopted_after_black_and_rejoin() {
    retry_trial(false, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsaved_tier_cannot_be_adopted_by_the_backup_or_next_rollback() {
    retry_trial(true, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_without_a_shape_does_not_invent_a_lock() {
    retry_trial(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delayed_error_cannot_consume_the_replacements_watch() {
    use crate::engine::capture::hdmirx::node::SourceChanges;
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let old = engine.inner.lock().session.as_ref().unwrap().legs[0].elements[0].clone();
    let router = CaptureErrorRouter::live(engine.inner.clone());
    router.route(Some(old.upcast_ref()), "first error");
    assert_eq!(current(&engine).0, "standby");
    record
        .until(|| record.last().program.lock().last() == Some(&16))
        .await;
    engine.settled_rebind_tick();
    assert_eq!(current(&engine).0, "rear", "{}", rejoin_details(&engine));
    let watch = Arc::new(SourceChanges::Mock(AtomicBool::new(true)));
    engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .rebind
        .as_mut()
        .unwrap()
        .source_changes
        .insert("rear".into(), watch.clone());
    let stale = router.route(Some(old.upcast_ref()), "duplicate error");
    let active = current(&engine).0;
    let unread = watch.take_changed().unwrap();
    engine.stop(None).await.unwrap();
    assert!(
        stale.is_none() && unread && active == "rear",
        "active={active} unread={unread}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_claim_does_not_consume_an_hdmi_loss_on_the_wrong_tick() {
    use crate::engine::capture::hdmirx::node::SourceChanges;
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let claim = engine.test_claim_change("hold", crate::engine::authority::CutIn::Apply);
    engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .rebind
        .as_mut()
        .unwrap()
        .source_changes
        .insert(
            "rear".into(),
            SourceChanges::Mock(AtomicBool::new(true)).into(),
        );
    *record.scene.lock() = Scene::Absent;
    engine.capture_rebind_tick();
    drop(claim);
    engine.capture_rebind_tick();
    let active = current(&engine).0;
    if active == "standby" {
        record
            .until(|| record.last().program.lock().last() == Some(&16))
            .await;
    }
    *record.scene.lock() = Scene::Open;
    engine.settled_rebind_tick();
    let returned = current(&engine).0;
    let details = rejoin_details(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(
        (active.as_str(), returned.as_str()),
        ("standby", "rear"),
        "{details}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_switch_rearms_proof_without_reusing_the_first_picture() {
    for last in ["front", "rear"] {
        let fixture = Fixture::new();
        let (engine, record) = setup_cameras(&fixture, &["front", "rear"], false);
        *record.scene.lock() = Scene::One;
        let mut first = params("none");
        first.input_id = Some("front".into());
        engine.start(first).await.unwrap();
        record
            .until(|| {
                engine
                    .inner
                    .lock()
                    .session
                    .as_ref()
                    .unwrap()
                    .liveness
                    .count()
                    >= 2
            })
            .await;
        for input in ["rear", "front"]
            .into_iter()
            .take(if last == "front" { 2 } else { 1 })
        {
            engine
                .switch_input(SwitchInputParams {
                    input_id: input.into(),
                    mode: InputMode::Manual,
                })
                .await
                .unwrap();
        }
        engine.known_good_tick();
        let premature = engine.known_good_confirmed();
        *record.scene.lock() = Scene::Open;
        record.confirm(&engine).await;
        let target = engine.known_good_confirmed().unwrap();
        record.reject.store(true, Ordering::SeqCst);
        let reply = engine
            .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
            .await
            .unwrap();
        let active = current(&engine).0;
        engine.stop(None).await.unwrap();
        assert!(premature.is_none());
        assert_eq!(target.input_id.as_deref(), Some(last));
        assert_eq!(reply.phase.as_str(), "reverted");
        assert_eq!(active, last);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_program_queue_must_not_trap_the_release_owner() {
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let (source, sink, queue) = {
        let inner = engine.inner.lock();
        let s = inner.session.as_ref().unwrap();
        let out = s.switch.as_ref().unwrap().static_pad("src").unwrap();
        (
            s.legs[0].elements[0].clone(),
            s.legs[0].sink_pad.clone(),
            out.peer().unwrap().parent_element().unwrap(),
        )
    };
    queue.set_property("max-size-buffers", 1u32);
    let full = Arc::new(Notify::new());
    let signal = full.clone();
    queue.connect("overrun", false, move |_| {
        signal.notify_one();
        None
    });
    let (send, receive) = std::sync::mpsc::channel();
    let receive = Mutex::new(receive);
    let released = Arc::new(AtomicBool::new(false));
    let witness = released.clone();
    let out = queue.static_pad("src").unwrap();
    out.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH,
        move |_, info| {
            if info
                .event()
                .is_some_and(|e| e.type_() == gst::EventType::FlushStart)
            {
                let _ = send.send(());
            }
            gst::PadProbeReturn::Ok
        },
    )
    .unwrap();
    out.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        witness.store(
            receive.lock().recv_timeout(Duration::from_secs(6)).is_ok(),
            Ordering::SeqCst,
        );
        gst::PadProbeReturn::Remove
    })
    .unwrap();
    timeout(Duration::from_secs(2), full.notified())
        .await
        .unwrap();
    let router = CaptureErrorRouter::live(engine.inner.clone());
    router.route(Some(source.upcast_ref()), "camera lost while blocked");
    let still_linked = sink.is_linked();
    engine.stop(None).await.unwrap();
    assert!(
        still_linked,
        "the busy request pad must stay in pipeline custody"
    );
    assert!(
        released.load(Ordering::SeqCst),
        "only a real FLUSH_START can release this consumer"
    );
    assert!(sink.parent().is_none() && source.parent().is_none());
    assert_eq!(source.current_state(), gst::State::Null);
}
