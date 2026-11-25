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
use parking_lot::{ReentrantMutex, ReentrantMutexGuard};
use serde_json::Value;

use super::super::audio_mix::{build_program_mix_with_factory, MixBuild, ProgramAudioMix};
use super::super::capture_resilience::StartOrigin;

// Independent live graphs compete for clock deadlines; rebuild fixtures nest on one test thread.
static FIXTURE_LOCK: ReentrantMutex<()> = ReentrantMutex::new(());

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

pub struct Harness {
    _stop: PipelineStop,
    pub pipeline: gst::Pipeline,
    pub engine: super::Engine,
    pub mix: ProgramAudioMix,
    receivers: BTreeMap<u8, mpsc::Receiver<Chunk>>,
    path: PathBuf,
    _serial: ReentrantMutexGuard<'static, ()>,
}

impl Harness {
    pub fn new(config: Value) -> Self {
        let serial = FIXTURE_LOCK.lock();
        gst::init().unwrap();
        let engine = super::engine();
        let mut audio: AudioConfig = serde_json::from_value(config).unwrap();
        audio.codec = Some("opus".into());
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
                backend: AudioBackend::Alsa,
                origin: StartOrigin::Operator,
                recovered: &std::collections::BTreeSet::new(),
            },
            &engine.device_registry,
            {
                let opened = AtomicUsize::new(0);
                let live = pipeline.downgrade();
                Arc::new(move |spec| {
                    let (card, frequency) = match spec.prop_value("device").unwrap() {
                        "hw:CARD=A" => ("A", 440.0),
                        "hw:CARD=B" => ("B", 1000.0),
                        "hw:CARD=C" => ("C", 660.0),
                        "hw:CARD=USB" => ("USB", 880.0),
                        other => panic!("unexpected device {other}"),
                    };
                    let source = tone(frequency);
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
                    Ok(source)
                })
            },
        )
        .unwrap();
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
            pipeline,
            engine,
            mix,
            receivers,
            path,
            _serial: serial,
        }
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

    fn sources(&self, card: &str) -> Vec<gst::Element> {
        let prefix = format!("test_{card}_");
        self.pipeline
            .iterate_recurse()
            .into_iter()
            .map(Result::unwrap)
            .filter(|element| element.name().starts_with(&prefix))
            .collect()
    }

    /// Capture sources this card has open in the pipeline now.
    pub fn captures(&self, card: &str) -> usize {
        self.sources(card).len()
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
        upstream(&tee)
    }

    pub fn running_ns(&self) -> u64 {
        self.pipeline.current_running_time().unwrap().nseconds()
    }

    /// Left-channel PCM reaching `track`'s audio encoder, with its running time there.
    pub fn encoder_input(&self, track: u8) -> mpsc::Receiver<Timed> {
        let name = if track == 1 {
            "a_delay".to_string()
        } else {
            format!("a_delay_{track}")
        };
        let pad = self
            .pipeline
            .by_name(&name)
            .unwrap()
            .static_pad("src")
            .unwrap()
            .peer()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let buffer = info.buffer().unwrap();
            let segment = pad.sticky_event::<gst::event::Segment>(0).unwrap();
            let start = segment
                .segment()
                .downcast_ref::<gst::ClockTime>()
                .unwrap()
                .to_running_time(buffer.pts().unwrap())
                .unwrap();
            let _ = tx.send(Timed {
                start_ns: start.nseconds(),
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
