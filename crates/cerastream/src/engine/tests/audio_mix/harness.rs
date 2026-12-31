use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cerastream_core::config::AudioBackend;
use cerastream_ipc::messages::AudioConfig;
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::{Mutex, ReentrantMutex, ReentrantMutexGuard};
use serde_json::Value;

use super::super::audio_mix::{build_program_mix_with_factory, MixBuild, ProgramAudioMix};
use super::super::capture_resilience::StartOrigin;

#[path = "fixture_clock.rs"]
mod fixture_clock;
pub use fixture_clock::FixtureClock;
#[path = "rebind_timing.rs"]
mod rebind_timing;

// Independent live graphs compete for clock deadlines; rebuild fixtures nest on one test thread.
static FIXTURE_LOCK: ReentrantMutex<()> = ReentrantMutex::new(());

thread_local! {
    static BACKEND: std::cell::Cell<AudioBackend> = const { std::cell::Cell::new(AudioBackend::Alsa) };
}

/// Builds this thread's fixtures on PipeWire, the shipped default, until dropped.
pub struct OnPipeWire(());

impl OnPipeWire {
    pub fn new() -> Self {
        BACKEND.with(|backend| backend.set(AudioBackend::Pipewire));
        Self(())
    }
}

impl Drop for OnPipeWire {
    fn drop(&mut self) {
        BACKEND.with(|backend| backend.set(AudioBackend::Alsa));
    }
}

pub fn on_pipewire() -> bool {
    BACKEND.with(std::cell::Cell::get) == AudioBackend::Pipewire
}

/// Runs each of these tests once more on PipeWire.
macro_rules! also_on_pipewire {
    ($($test:ident),+ $(,)?) => {
        mod pipewire {
            $(
                #[test]
                fn $test() {
                    let _on = super::OnPipeWire::new();
                    super::$test();
                }
            )+
        }
    };
}
pub(crate) use also_on_pipewire;

pub struct PipelineStop(pub gst::Pipeline);

impl Drop for PipelineStop {
    fn drop(&mut self) {
        self.0.set_state(gst::State::Null).unwrap();
    }
}

pub struct NullTransport;
impl Transport for NullTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        Ok(bytes.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }
    fn stop(&self) {}
}

fn make(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory).build().unwrap()
}

/// Give each card a multiple of 200 Hz. It then has whole cycles in 5 ms, and a packet lost
/// from one tone does not read as another. See `absent`.
pub fn tone(frequency: f64) -> gst::Element {
    let source = make("audiotestsrc");
    source.set_property("is-live", true);
    source.set_property("freq", frequency);
    source.set_property("volume", 0.25f64);
    source.set_property("samplesperbuffer", 480i32);
    source
}

struct Chunk {
    pts: u64,
    samples: Vec<f64>,
}

/// Left-channel PCM at an encoder input, stamped with its running time there.
pub struct Timed {
    pub start_ns: u64,
    pub samples: Vec<f64>,
}

fn left_channel(buffer: &gst::BufferRef) -> Vec<f64> {
    let map = buffer.map_readable().unwrap();
    map.as_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|frame| f64::from(i16::from_le_bytes([frame[0], frame[1]])) / 32768.0)
        .collect()
}

fn running_time(pad: &gst::Pad, pts: gst::ClockTime) -> gst::ClockTime {
    let segment = pad.sticky_event::<gst::event::Segment>(0).unwrap();
    let segment = segment.segment().downcast_ref::<gst::ClockTime>().unwrap();
    segment.to_running_time(pts).unwrap()
}

/// Every capture source the factory handed out, by card. Kept, so one that is dropped
/// without being stopped still shows.
type Sources = Arc<Mutex<Vec<(String, gst::Element)>>>;
type OpenHook = Arc<Mutex<Option<(String, Box<dyn FnOnce() + Send>)>>>;

pub struct Harness {
    _stop: PipelineStop,
    sources: Sources,
    open_hook: OpenHook,
    timing: Arc<std::sync::OnceLock<rebind_timing::Timeline>>,
    pub pipeline: gst::Pipeline,
    pub engine: super::Engine,
    pub mix: ProgramAudioMix,
    receivers: BTreeMap<u8, mpsc::Receiver<Chunk>>,
    path: PathBuf,
    _serial: ReentrantMutexGuard<'static, ()>,
}

impl Harness {
    pub fn new(config: Value) -> Self {
        Self::build(config, false, None)
    }

    pub fn delayed_camera(config: Value) -> Self {
        let (harness, clock) = Self::on_fixture_clock(config);
        let volume = harness.pipeline.by_name("a_in_vol_1").unwrap();
        // The leg's switch fails over once it is 200 ms late.
        let late = gst::ClockTime::from_mseconds(100);
        clock.follow(&volume.static_pad("sink").unwrap(), late);
        harness
    }

    /// A mix whose clock waits for the sound of the first leg, so that a busy computer cannot
    /// make it late. Neither the leg's switch nor the mixer of Track 1 then leaves any out.
    pub fn first_leg_on_time(config: Value) -> Self {
        let (harness, clock) = Self::on_fixture_clock(config);
        let start = clock.time();
        harness.pipeline.set_start_time(gst::ClockTime::NONE);
        harness.pipeline.set_base_time(start);
        // The switch holds each packet until 21 ms after its start, and only then takes the
        // next one. It drops one that comes later than that after its own start.
        let late = gst::ClockTime::from_mseconds(16);
        clock.follow_from(start, &harness.first_switch_input(), late);
        // The mixer goes on without a packet 41 ms after its start.
        let late = gst::ClockTime::from_mseconds(30);
        let queue = harness.pipeline.by_name("a_in_queue_0_1").unwrap();
        clock.follow_from(start, &queue.static_pad("src").unwrap(), late);
        harness
    }

    fn on_fixture_clock(config: Value) -> (Self, FixtureClock) {
        gst::init().unwrap();
        let clock = gst::glib::Object::new::<FixtureClock>();
        let harness = Self::build(config, false, Some(clock.clone().upcast()));
        (harness, clock)
    }

    /// Where the first device that was opened enters its switch.
    fn first_switch_input(&self) -> gst::Pad {
        let mut bin = self.sources.lock()[0].1.parent();
        while let Some(at) = bin.and_downcast::<gst::Bin>() {
            let mut switches = at.iterate_all_by_element_factory_name("fallbackswitch");
            if let Ok(Some(switch)) = switches.next() {
                return switch.static_pad("sink_0").unwrap();
            }
            bin = at.parent();
        }
        panic!("a capture without a switch");
    }

    /// A mix whose program comes from a network source.
    pub fn network(config: Value) -> Self {
        Self::build(config, true, None)
    }

    fn build(config: Value, is_network: bool, clock: Option<gst::Clock>) -> Self {
        let serial = FIXTURE_LOCK.lock();
        let backend = BACKEND.with(std::cell::Cell::get);
        let sources = Sources::default();
        let open_hook = OpenHook::default();
        let timing = Arc::new(std::sync::OnceLock::<rebind_timing::Timeline>::new());
        gst::init().unwrap();
        let engine = super::engine_with(super::card);
        let mut audio: AudioConfig = serde_json::from_value(config).unwrap();
        audio.codec.get_or_insert_with(|| "opus".into());
        let pipeline = gst::Pipeline::new();
        let stop = PipelineStop(pipeline.clone());
        let mux = make("mpegtsmux");
        let sink = make("filesink");
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("audio-mix-{}-{nonce}.ts", std::process::id()));
        sink.set_property("location", path.to_str().unwrap());
        sink.set_property("sync", false);
        pipeline.add_many([&mux, &sink]).unwrap();
        mux.link(&sink).unwrap();
        let mix = build_program_mix_with_factory(
            MixBuild {
                pipeline: &pipeline,
                mux: &mux,
                audio: &audio,
                is_network,
                backend,
                origin: StartOrigin::Operator,
                recovered: &std::collections::BTreeSet::new(),
            },
            &engine.device_registry,
            {
                let opened = AtomicUsize::new(0);
                let live = pipeline.downgrade();
                let sources = Arc::clone(&sources);
                let open_hook = Arc::clone(&open_hook);
                let timing = Arc::clone(&timing);
                let clock = clock.clone();
                Arc::new(move |spec| {
                    let target = spec
                        .prop_value("device")
                        .or_else(|| spec.prop_value("target-object"))
                        .unwrap();
                    let card = target
                        .trim_start_matches("hw:CARD=")
                        .trim_start_matches("node-");
                    let hook = {
                        let mut hook = open_hook.lock();
                        if hook.as_ref().is_some_and(|(target, _)| target == card) {
                            hook.take()
                        } else {
                            None
                        }
                    };
                    if let Some((_, hook)) = hook {
                        hook();
                    }
                    let source = match card {
                        "A" => tone(400.0),
                        "B" => tone(1000.0),
                        "C" => tone(600.0),
                        "USB" => tone(800.0),
                        // Refused at the open.
                        "D" => {
                            return Err(cerastream_ipc::error::EngineError::Internal("busy".into()))
                        }
                        // Opens, and fails once it has to run.
                        "E" => {
                            let source = make("filesrc");
                            source.set_property("location", "/nonexistent/cerastream-test");
                            sources.lock().push((card.into(), source.clone()));
                            return Ok(source);
                        }
                        other => panic!("unexpected device {other}"),
                    };
                    sources.lock().push((card.into(), source.clone()));
                    // One name per open, so a second capture of one card is countable.
                    let open = opened.fetch_add(1, Ordering::Relaxed);
                    source.set_property("name", format!("test_{card}_{open}"));
                    // Opened while playing, a capture stamps from the current running time.
                    if let Some(now) = live.upgrade().and_then(|p| p.current_running_time()) {
                        source.set_property(
                            "timestamp-offset",
                            i64::try_from(now.nseconds()).unwrap(),
                        );
                    }
                    if let Some(trace) = timing.get() {
                        trace.opened(card, &source);
                    }
                    if let Some(clock) = &clock {
                        source.set_clock(Some(clock)).unwrap();
                    }
                    Ok(source)
                })
            },
        )
        .unwrap();
        if let Some(clock) = &clock {
            pipeline.use_clock(Some(clock));
        }
        add_video(&pipeline, &mux);
        let mut receivers = BTreeMap::new();
        for track in 1..=4 {
            if let Some(filter) = pipeline.by_name(&format!("a_mix_caps_{track}")) {
                let (tx, rx) = mpsc::channel();
                filter.static_pad("src").unwrap().add_probe(
                    gst::PadProbeType::BUFFER,
                    move |_, info| {
                        let buffer = info.buffer().unwrap();
                        let _ = tx.send(Chunk {
                            pts: buffer.pts().unwrap().mseconds(),
                            samples: left_channel(buffer),
                        });
                        gst::PadProbeReturn::Ok
                    },
                );
                receivers.insert(track, rx);
            }
        }
        Self {
            _stop: stop,
            sources,
            open_hook,
            timing,
            pipeline,
            engine,
            mix,
            receivers,
            path,
            _serial: serial,
        }
    }

    pub fn on_source_open(&self, card: &str, hook: impl FnOnce() + Send + 'static) {
        assert!(self
            .open_hook
            .lock()
            .replace((card.into(), Box::new(hook)))
            .is_none());
    }

    /// A session that runs this graph's mix.
    pub fn session(&self) -> super::super::Session {
        let mut session = super::super::Session::fake(Arc::new(NullTransport));
        session.pipeline = self.pipeline.clone();
        session.encoder = None;
        session.audio_mix = Some(self.mix.clone());
        session
    }

    pub fn play(&self) {
        self.pipeline.set_state(gst::State::Playing).unwrap();
    }

    pub fn window(&self, track: u8, from_ms: u64, to_ms: u64) -> Vec<f64> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut samples = vec![0.0; usize::try_from((to_ms - from_ms) * 48).unwrap()];
        loop {
            let chunk = self.receivers[&track]
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("live track samples");
            if let Some(trace) = self.timing.get() {
                trace.read(&chunk);
            }
            if chunk.pts >= to_ms {
                break;
            }
            for (index, sample) in chunk.samples.iter().enumerate() {
                let frame = chunk.pts * 48 + u64::try_from(index).unwrap();
                if (from_ms * 48..to_ms * 48).contains(&frame) {
                    samples[usize::try_from(frame - from_ms * 48).unwrap()] = *sample;
                }
            }
        }
        self.assert_no_error();
        samples
    }

    pub fn next_second(&self, track: u8, deadline: Instant) -> Vec<f64> {
        let mut samples = Vec::new();
        while samples.len() < 48_000 {
            let chunk = self.receivers[&track]
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("next second of live audio");
            samples.extend(chunk.samples);
        }
        self.assert_no_error();
        samples
    }

    pub fn actuator(&self) -> ActuatorStop {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let mix = self.mix.clone();
        let registry = self.engine.device_registry();
        let thread = thread::spawn(move || {
            super::super::audio_mix::mix_actuator_loop(mix, registry, thread_stop);
        });
        ActuatorStop {
            stop,
            thread: Some(thread),
        }
    }

    pub fn sources(&self, card: &str) -> Vec<gst::Element> {
        let in_a_pipeline = |source: &gst::Element| {
            let mut top = source.parent();
            while let Some(parent) = top.as_ref().and_then(GstObjectExt::parent) {
                top = Some(parent);
            }
            top.is_some_and(|top| top.is::<gst::Pipeline>())
        };
        self.sources
            .lock()
            .iter()
            .filter(|(of, source)| of == card && in_a_pipeline(source))
            .map(|(_, source)| source.clone())
            .collect()
    }

    /// How often this card was opened.
    pub fn opens(&self, card: &str) -> usize {
        let sources = self.sources.lock();
        sources.iter().filter(|(of, _)| of == card).count()
    }

    /// Capture sources this card has in a graph now: the program on ALSA, its own bridge
    /// on PipeWire.
    pub fn captures(&self, card: &str) -> usize {
        self.sources(card).len()
    }

    /// The capture sources that still run, whichever graph they are in.
    pub fn capturing(&self) -> Vec<String> {
        self.sources
            .lock()
            .iter()
            .filter(|(_, source)| source.current_state() != gst::State::Null)
            .map(|(_, source)| source.name().to_string())
            .collect()
    }

    pub fn stop_source(&self, id: &str) {
        let [source] = self.sources(id).try_into().unwrap();
        source.set_state(gst::State::Null).unwrap();
    }

    /// The device/silence switch feeding input `index`, behind its capture tee.
    pub fn capture_switch(&self, index: usize) -> gst::Element {
        let upstream = |element: &gst::Element| {
            element
                .static_pad("sink")
                .unwrap()
                .peer()
                .unwrap()
                .parent_element()
                .unwrap()
        };
        let tee = upstream(&self.pipeline.by_name(&format!("a_in_vol_{index}")).unwrap());
        assert_eq!(tee.factory().unwrap().name(), "tee");
        let capture = tee.static_pad("sink").unwrap().peer().unwrap();
        let switch = capture
            .downcast::<gst::GhostPad>()
            .unwrap()
            .target()
            .unwrap();
        switch.parent_element().unwrap()
    }

    /// The bin that owns the capture input `index` reads.
    pub fn capture_bin(&self, index: usize) -> gst::Bin {
        let switch = self.capture_switch(index);
        switch.parent().unwrap().downcast().unwrap()
    }

    pub fn running_ns(&self) -> u64 {
        self.pipeline.current_running_time().unwrap().nseconds()
    }

    pub fn encoder_sink(&self, track: u8) -> gst::Pad {
        let name = if track == 1 {
            "a_delay".to_string()
        } else {
            format!("a_delay_{track}")
        };
        self.pipeline
            .by_name(&name)
            .unwrap()
            .static_pad("src")
            .unwrap()
            .peer()
            .unwrap()
    }

    /// Left-channel PCM reaching `track`'s audio encoder, with its running time there.
    pub fn encoder_input(&self, track: u8) -> mpsc::Receiver<Timed> {
        let pad = self.encoder_sink(track);
        let (tx, rx) = mpsc::channel();
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let buffer = info.buffer().unwrap();
            let _ = tx.send(Timed {
                start_ns: running_time(pad, buffer.pts().unwrap()).nseconds(),
                samples: left_channel(buffer),
            });
            gst::PadProbeReturn::Ok
        });
        rx
    }

    pub fn attach_embedded_tone(&self) {
        let source = tone(1000.0);
        self.pipeline.add(&source).unwrap();
        let mux = self
            .pipeline
            .children()
            .into_iter()
            .find(|element| {
                element
                    .factory()
                    .is_some_and(|factory| factory.name() == "mpegtsmux")
            })
            .unwrap();
        let branch = super::super::network::NetworkAudioBranch {
            encoder: "opusenc",
            parser: "opusparse",
        };
        super::super::network::attach_embedded_audio(
            &self.pipeline,
            &mux,
            &branch,
            &source.static_pad("src").unwrap(),
            0,
        )
        .unwrap();
        source.sync_state_with_parent().unwrap();
    }

    pub fn assert_no_error(&self) {
        let error = self
            .pipeline
            .bus()
            .unwrap()
            .pop_filtered(&[gst::MessageType::Error]);
        assert!(error.is_none(), "{error:?}");
    }

    pub fn finish_capture(&self) -> Capture {
        let _drain = crate::engine::capture_eos::Drain::begin(&self.pipeline);
        self.pipeline.send_event(gst::event::Eos::new());
        let message = self
            .pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("capture ends");
        assert!(
            matches!(message.view(), gst::MessageView::Eos(_)),
            "{message:?}"
        );
        self.pipeline.set_state(gst::State::Null).unwrap();
        Capture(self.path.clone())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.pipeline.set_state(gst::State::Null).unwrap();
        if self.path.exists() {
            std::fs::remove_file(&self.path).unwrap();
        }
    }
}

pub struct ActuatorStop {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Drop for ActuatorStop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn add_video(pipeline: &gst::Pipeline, mux: &gst::Element) {
    let source = make("videotestsrc");
    source.set_property("is-live", true);
    let caps = make("capsfilter");
    caps.set_property(
        "caps",
        "video/x-raw,format=I420,width=320,height=180,framerate=30/1"
            .parse::<gst::Caps>()
            .unwrap(),
    );
    let encoder = make("x264enc");
    encoder.set_property_from_str("tune", "zerolatency");
    encoder.set_property_from_str("speed-preset", "ultrafast");
    let parser = make("h264parse");
    let queue = make("queue");
    pipeline
        .add_many([&source, &caps, &encoder, &parser, &queue])
        .unwrap();
    gst::Element::link_many([&source, &caps, &encoder, &parser, &queue, mux]).unwrap();
}

pub struct Capture(PathBuf);
#[path = "startup.rs"]
mod startup;

impl Capture {
    pub fn assert_streams_and_av_origin(&self, count: usize) {
        let streams = self.probe("-show_streams");
        eprintln!(
            "audio_mix ffprobe -show_streams:\n{}",
            serde_json::to_string_pretty(&streams).unwrap()
        );
        assert_eq!(
            streams["streams"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s["codec_type"] == "audio")
                .count(),
            count
        );
        let packets = self.probe("-show_packets");
        let packets = packets["packets"].as_array().unwrap();
        let first_pts = |kind| {
            packets.iter().find(|p| p["codec_type"] == kind).unwrap()["pts_time"]
                .as_str()
                .unwrap()
                .parse::<f64>()
                .unwrap()
        };
        let offset = (first_pts("audio") - first_pts("video")) * 1000.0;
        eprintln!("audio_mix A/V origin offset={offset:.3}ms");
        assert!(offset.abs() <= 80.0, "{offset}ms");
    }

    fn probe(&self, mode: &str) -> Value {
        let output = Command::new("ffprobe")
            .args(["-v", "error", mode, "-of", "json"])
            .arg(&self.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    pub fn decode_track(&self, track: u8) -> Vec<f64> {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&self.0)
            .args([
                "-map",
                &format!("0:a:{track}"),
                "-ac",
                "1",
                "-ar",
                "48000",
                "-f",
                "s16le",
                "-",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let samples: Vec<f64> = output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| f64::from(i16::from_le_bytes([frame[0], frame[1]])) / 32768.0)
            .collect();
        assert!(samples.len() >= 57_600);
        samples[9600..57_600].to_vec()
    }
}

/// The tone's level in each 100 ms. Over a whole second one 2.5 ms dropout in another tone
/// reads as this one above -70 dB, and one in this tone as a lower level.
fn slices(samples: &[f64], frequency: f64) -> Vec<f64> {
    let slices = samples.as_chunks::<4800>().0;
    assert!(!slices.is_empty());
    slices.iter().map(|s| goertzel(s, frequency)).collect()
}

/// The tone is gone: from every slice, whatever leaks into one from a neighbour's dropouts,
/// and for 5 ms on end from nine of ten 10 ms blocks. A tone on air leaves no such rest. A
/// neighbour's late packets do: each costs it one piece at the end of a mixed packet, and
/// either that piece or what is left of the packet lasts for 5 ms.
pub fn absent(samples: &[f64], frequency: f64, what: &str) {
    let levels = slices(samples, frequency);
    let blocks = (samples.len() - 240) / 480;
    let rests = |block: usize| {
        (block * 480..(block + 1) * 480)
            .any(|at| goertzel(&samples[at..at + 240], frequency) < -70.0)
    };
    let on_air = (0..blocks).filter(|block| !rests(*block)).count();
    assert!(
        levels.iter().all(|db| *db < -30.0) && 10 * on_air <= blocks,
        "{what}: {frequency}Hz is on air: {levels:.1?}, without a rest in {on_air} of {blocks} blocks"
    );
}

/// The tone's level where no dropout lowers it.
pub fn tone_db(samples: &[f64], frequency: f64) -> f64 {
    slices(samples, frequency)
        .into_iter()
        .fold(f64::MIN, f64::max)
}

pub fn goertzel(samples: &[f64], frequency: f64) -> f64 {
    let coefficient = 2.0 * (std::f64::consts::TAU * frequency / 48_000.0).cos();
    let (mut previous, mut before) = (0.0, 0.0);
    for &sample in samples {
        let current = sample + coefficient * previous - before;
        before = previous;
        previous = current;
    }
    let power = (previous * previous + before * before - coefficient * previous * before).max(0.0);
    let amplitude = 2.0 * power.sqrt() / f64::from(u32::try_from(samples.len()).unwrap());
    20.0 * amplitude.max(1e-12).log10()
}

/// A second of the microphone, which loses `gap` of every 10 ms, with a faint camera at times.
fn program(gap: std::ops::Range<usize>, camera: std::ops::Range<usize>) -> Vec<f64> {
    let tone = |at: usize, frequency: f64| {
        let seconds = f64::from(u32::try_from(at).unwrap()) / 48_000.0;
        (std::f64::consts::TAU * frequency * seconds).sin()
    };
    let sample = |at: usize| {
        let microphone = if gap.contains(&(at % 480)) { 0.0 } else { 0.25 };
        let camera = if camera.contains(&at) { 0.001 } else { 0.0 };
        microphone * tone(at, 1000.0) + camera * tone(at, 400.0)
    };
    (0..48_000).map(sample).collect()
}

#[test]
fn a_neighbours_dropouts_are_not_the_tone() {
    for lost in [7, 240, 474] {
        absent(&program(480 - lost..480, 0..0), 400.0, "the silent camera");
    }
}

#[test]
#[should_panic(expected = "400Hz is on air")]
fn a_faint_tone_is_found_among_a_neighbours_dropouts() {
    absent(&program(473..480, 9_600..16_800), 400.0, "the camera");
}
