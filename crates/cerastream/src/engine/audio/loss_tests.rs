//! A microphone that goes away leaves silence in the program's sound, not a hole.

use super::*;
use std::sync::mpsc;
use std::thread::JoinHandle;

use cerastream_core::sources::{DiscoveredDevice, NullSink, PipeWireNodeIdentity};

const MICROPHONE: &str = "alsa_input.usb-microphone";
const OTHER: &str = "alsa_input.other-microphone";
const BOUND: Duration = Duration::from_secs(12);
const MS: u64 = 1_000_000;

/// One buffer that left the device/silence switch.
struct Heard {
    start: u64,
    end: u64,
    silent: bool,
}

/// A program with one microphone, its actuator and an Opus track.
struct Program {
    pipeline: gst::Pipeline,
    branch: Arc<Mutex<ProgramAudioBranch>>,
    registry: Arc<std::sync::Mutex<DeviceRegistry>>,
    stop: Arc<AtomicBool>,
    actuator: Option<JoinHandle<()>>,
    /// The open captures of the microphone, the last one in use.
    opened: Arc<Mutex<Vec<gst::Element>>>,
    /// The microphone delivers nothing stamped before this running time.
    quiet_until: Arc<AtomicU64>,
    heard: mpsc::Receiver<Heard>,
    packets: Arc<Mutex<Vec<u64>>>,
}

impl Drop for Program {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(actuator) = self.actuator.take() {
            actuator.thread().unpark();
            actuator.join().unwrap();
        }
        self.pipeline.set_state(gst::State::Null).unwrap();
    }
}

fn listed(name: &str) -> DiscoveredDevice {
    let device = DiscoveredDevice::audio(name, name).with_alsa_card_id(name);
    device.with_pipewire_node(PipeWireNodeIdentity {
        node_name: Some(name.into()),
        ..PipeWireNodeIdentity::default()
    })
}

impl Program {
    fn start(backend: AudioBackend) -> Self {
        gst::init().unwrap();
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let now = Instant::now();
        registry.observe_added(listed(MICROPHONE), now);
        registry.observe_added(listed(OTHER), now);
        registry.flush(now);
        let selection = match backend {
            AudioBackend::Alsa => format!("hw:CARD={MICROPHONE}"),
            AudioBackend::Pipewire => MICROPHONE.into(),
        };
        let device = resolve_audio_device(backend, &selection, &registry).unwrap();

        let pipeline = gst::Pipeline::new();
        fix_program_clock(&pipeline, backend);
        let opened = Arc::new(Mutex::new(Vec::new()));
        let quiet_until = Arc::new(AtomicU64::new(0));
        let factory: Arc<AudioSourceFactory> = {
            let (program, opened) = (pipeline.downgrade(), Arc::clone(&opened));
            let quiet_until = Arc::clone(&quiet_until);
            Arc::new(move |_| {
                let source = make("audiotestsrc")?;
                source.set_property("is-live", true);
                let now = program.upgrade().and_then(|p| p.current_running_time());
                let now = now.unwrap_or_default().nseconds();
                source.set_property("timestamp-offset", i64::try_from(now).unwrap());
                let quiet_until = Arc::clone(&quiet_until);
                source.static_pad("src").unwrap().add_probe(
                    gst::PadProbeType::BUFFER,
                    move |_, info| {
                        let start = info.buffer().unwrap().pts().unwrap().nseconds();
                        if start < quiet_until.load(Ordering::Acquire) {
                            gst::PadProbeReturn::Drop
                        } else {
                            gst::PadProbeReturn::Ok
                        }
                    },
                );
                opened.lock().push(source.clone());
                Ok(source)
            })
        };
        let branch = build_device_audio_source(
            &pipeline,
            MICROPHONE,
            &device,
            factory,
            InitialAudio::Required,
            "loss",
        )
        .unwrap();
        let mux = make("mpegtsmux").unwrap();
        let sink = make("fakesink").unwrap();
        sink.set_property("sync", false);
        sink.set_property("async", false);
        pipeline.add_many([&mux, &sink]).unwrap();
        mux.link(&sink).unwrap();
        let (encoder, parser) = (make("opusenc").unwrap(), make("opusparse").unwrap());
        let track =
            build_program_audio_tail(&pipeline, &mux, branch.output(), &encoder, &parser).unwrap();
        let packets = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::clone(&packets);
        track.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let start = info.buffer().unwrap().pts().unwrap();
            sent.lock().push(start.nseconds());
            gst::PadProbeReturn::Ok
        });
        let (tx, heard) = mpsc::channel();
        let output = branch.output().static_pad("src").unwrap();
        output.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let buffer = info.buffer().unwrap();
            let start = buffer.pts().unwrap().nseconds();
            let samples = buffer.map_readable().unwrap();
            let samples = samples.as_slice().as_chunks::<2>().0;
            let _ = tx.send(Heard {
                start,
                end: start + buffer.duration().unwrap().nseconds(),
                silent: samples
                    .iter()
                    .all(|sample| i16::from_le_bytes(*sample).unsigned_abs() <= 1),
            });
            gst::PadProbeReturn::Ok
        });
        pipeline.set_state(gst::State::Playing).unwrap();

        let branch = Arc::new(Mutex::new(branch));
        let registry = Arc::new(std::sync::Mutex::new(registry));
        let stop = Arc::new(AtomicBool::new(false));
        let actuator = {
            let (branch, registry) = (Arc::clone(&branch), Arc::clone(&registry));
            let stop = Arc::clone(&stop);
            thread::spawn(move || audio_actuator_loop(branch, registry, stop))
        };
        Self {
            pipeline,
            branch,
            registry,
            stop,
            actuator: Some(actuator),
            opened,
            quiet_until,
            heard,
            packets,
        }
    }

    /// What the program carries until one side, sound or silence, has lasted this long. A hole at a loss lies
    /// between the call before it and the one after, so [`hole`] needs both.
    fn listen(&self, silent: bool, lasting: u64) -> Vec<Heard> {
        let deadline = Instant::now() + BOUND;
        let (mut all, mut run) = (Vec::new(), 0);
        while run < lasting {
            let left = deadline.saturating_duration_since(Instant::now());
            let next: Heard = self.heard.recv_timeout(left).expect("the program's sound");
            run = if next.silent == silent {
                run + (next.end - next.start)
            } else {
                0
            };
            all.push(next);
        }
        all
    }

    /// The capture ends the way PipeWire ends one whose device was unplugged.
    fn unplug(&self) {
        self.quiet_until.store(u64::MAX, Ordering::Release);
        let source = self.opened.lock().last().unwrap().clone();
        let error = gst::message::Error::builder(
            gst::ResourceError::Failed,
            "stream error: defined target not found",
        );
        source.post_message(error.src(&source).build()).unwrap();
    }

    fn roster(&self, change: impl FnOnce(&mut DeviceRegistry, Instant)) {
        let now = Instant::now();
        let mut registry = self.registry.lock().unwrap();
        change(&mut registry, now);
        registry.flush(now);
    }

    /// How far the step between two packets of the track is off the 20 ms of an Opus packet
    /// at worst, in microseconds. More than that is a hole and less is a step back.
    fn worst_step(&self) -> i64 {
        let packets = self.packets.lock();
        // The first packet is shorter by the encoder's own delay.
        let steps = packets[1..].array_windows();
        let off = steps.map(|[a, b]| (*b as i64 - *a as i64) / 1_000 - 20_000);
        off.max_by_key(|off| off.abs()).unwrap()
    }
}

/// The longest uncovered time between two buffers, in milliseconds.
fn hole(heard: &[Heard]) -> u64 {
    let holes = heard
        .array_windows()
        .map(|[a, b]| b.start.saturating_sub(a.end));
    holes.max().unwrap() / MS
}

#[test]
fn an_unplugged_microphone_leaves_silence_and_no_hole() {
    let program = Program::start(AudioBackend::Pipewire);
    let mut heard = program.listen(false, 500 * MS);
    program.unplug();
    heard.extend(program.listen(true, 500 * MS));
    let hole = hole(&heard);
    assert!(hole <= 2, "no sound of any kind for {hole} ms");
    let off = program.worst_step();
    assert!(off.abs() <= 100, "a packet is off by {off} us");
    assert_eq!(program.branch.lock().active_id(), AUDIO_SILENCE_LEG_ID);
}

#[test]
fn a_late_microphone_is_not_cut_to_silence() {
    let program = Program::start(AudioBackend::Pipewire);
    let mut heard = program.listen(false, 500 * MS);
    // Another microphone leaves meanwhile.
    program.roster(|registry, now| registry.observe_removed(OTHER, now));
    let back = heard.last().unwrap().end + 600 * MS;
    program.quiet_until.store(back, Ordering::Release);
    heard.extend(program.listen(false, 1500 * MS));
    assert!(hole(&heard) >= 500, "the microphone was never late");
    assert!(heard.iter().all(|buffer| !buffer.silent));
    assert_eq!(program.branch.lock().active_id(), MICROPHONE);
    assert_eq!(program.opened.lock().len(), 1);
}

#[test]
fn a_microphone_that_returns_is_heard_again_and_time_never_steps_back() {
    let program = Program::start(AudioBackend::Pipewire);
    let mut heard = program.listen(false, 500 * MS);
    program.unplug();
    program.roster(|registry, now| registry.observe_removed(MICROPHONE, now));
    heard.extend(program.listen(true, 500 * MS));
    program.quiet_until.store(0, Ordering::Release);
    program.roster(|registry, now| registry.observe_added(listed(MICROPHONE), now));
    heard.extend(program.listen(false, 500 * MS));
    assert!(heard.array_windows().all(|[a, b]| a.start < b.start));
    let off = program.worst_step();
    assert!(off.abs() <= 100, "a packet is off by {off} us");
    assert_eq!(program.branch.lock().active_id(), MICROPHONE);
    assert_eq!(program.opened.lock().len(), 2);
}

/// Nothing reports it, and the device is still listed, as with HDMI sound whose cable is pulled. It could
/// just be late, so it gets its second, and then there is silence.
#[test]
fn a_microphone_that_stops_without_a_report_is_silent_after_its_second() {
    for backend in [AudioBackend::Alsa, AudioBackend::Pipewire] {
        let program = Program::start(backend);
        let mut heard = program.listen(false, 500 * MS);
        program.quiet_until.store(u64::MAX, Ordering::Release);
        heard.extend(program.listen(true, 500 * MS));
        let hole = hole(&heard);
        assert!((600..=1_500).contains(&hole), "{backend}: {hole} ms");
        assert_eq!(program.branch.lock().active_id(), AUDIO_SILENCE_LEG_ID);
    }
}

/// An ALSA card reports nothing itself, so its removal from the device list has to do.
#[test]
fn a_microphone_that_left_the_device_list_is_silent_at_the_next_check() {
    for backend in [AudioBackend::Alsa, AudioBackend::Pipewire] {
        let program = Program::start(backend);
        let mut heard = program.listen(false, 500 * MS);
        program.quiet_until.store(u64::MAX, Ordering::Release);
        program.roster(|registry, now| registry.observe_removed(MICROPHONE, now));
        heard.extend(program.listen(true, 500 * MS));
        let hole = hole(&heard);
        assert!(hole <= 500, "{backend}: no sound of any kind for {hole} ms");
    }
}

#[test]
fn an_ended_capture_makes_a_check_due_at_once_but_never_after_stop() {
    let (end, stop) = (CaptureEnd::default(), AtomicBool::new(false));
    end.reported.store(true, Ordering::Release);
    assert!(end.poll_due(&stop, Duration::from_secs(600)));
    stop.store(true, Ordering::Release);
    assert!(!end.poll_due(&stop, Duration::from_secs(600)));
}
