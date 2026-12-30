//! Opt-in characterization; every daemon and GStreamer connection is private.
//! See docs/notes/audio-clock-characterization.md for prerequisites and verdicts.

#![cfg(target_os = "linux")]

#[path = "../src/engine/audio_bridge.rs"]
mod audio_bridge;
#[path = "common/child.rs"]
mod child;
#[path = "real_pipewire/discovery.rs"]
mod discovery;
#[path = "../src/engine/encode/elements.rs"]
mod encode;
#[path = "real_pipewire/graph.rs"]
mod graph;
#[path = "real_pipewire/handover.rs"]
mod handover;
#[path = "real_pipewire/microphone.rs"]
mod microphone;
#[path = "real_pipewire/session.rs"]
pub mod session;

use std::sync::mpsc;
use std::time::Duration;

use cerastream_core::config::AudioBackend;
use cerastream_core::graph::{properties::apply_properties, RealizedGraph};
use cerastream_core::preview::meter_sidecar::build_meter_sidecar_spec_with_backend;
use cerastream_core::sources::spec::audio_capture_source;
use gstreamer as gst;
use gstreamer::prelude::*;
use session::Fixture;

#[test]
fn pw_top_parses_sync_and_async_followers_in_the_final_snapshot() {
    let creating = "C 27 0 Dummy-Driver\nC 29 0 source\nC 46 0 stream\n";
    for (snapshot, expected) in [
        (
            "R 29 1024 source\nR 46 0 = stream\nS 27 0 Dummy-Driver\n",
            (29, 29),
        ),
        (
            "R 27 1024 Dummy-Driver\nR 29 0 + source\nR 46 0 = stream\n",
            (27, 27),
        ),
    ] {
        assert_eq!(
            graph::driver_ids(&format!("{creating}{snapshot}"), 29, 46),
            expected
        );
    }
}

#[test]
fn audio_discovery_survives_backend_changes_and_releases_on_shutdown() {
    use cerastream_core::sources::{monitor::AudioDiscovery, DeviceRegistry, NullSink};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    session::run(
        "audio_discovery_survives_backend_changes_and_releases_on_shutdown",
        Fixture::Clock {
            source_group: false,
        },
        |_| {
            gst::init().unwrap();
            let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider").unwrap();
            assert!(!provider.is_started());
            let discovery = AudioDiscovery::default();
            let registry = Arc::new(Mutex::new(DeviceRegistry::new(Arc::new(NullSink))));
            use AudioBackend::{Alsa, Pipewire};
            for backend in [Pipewire, Alsa, Pipewire] {
                DeviceRegistry::clear_shared_audio(&registry);
                assert!(registry.lock().unwrap().list().is_empty());
                let mut monitor = discovery.spawn(Arc::clone(&registry), backend).unwrap();
                monitor
                    .initialize_until(Instant::now() + session::BUDGET)
                    .unwrap();
                assert!(monitor.wait_initial_enumeration(session::BUDGET));
                if backend == Pipewire {
                    assert!(registry.lock().unwrap().list().iter().any(|device| {
                        device
                            .pipewire_node
                            .as_ref()
                            .and_then(|n| n.node_name.as_deref())
                            == Some("cerastream-test-source")
                    }));
                }
                monitor
                    .stop_until(Instant::now() + session::BUDGET)
                    .unwrap();
                assert!(provider.is_started());
            }
            drop(discovery);
            assert!(!provider.is_started());
        },
    );
}

#[test]
fn c1_virtual_capture_drives_the_stream() {
    session::run(
        "c1_virtual_capture_drives_the_stream",
        Fixture::Clock {
            source_group: false,
        },
        |session| {
            let pipeline = capture();
            session.graph.wait_running();
            let drivers = session.graph.drivers();
            println!("C1 PASS: {drivers:?}");
            assert_eq!(drivers.source, "cerastream-test-source");
            assert_eq!(drivers.stream, "cerastream-test-source");
            drop(pipeline);
        },
    );
}

#[test]
fn c2_stream_group_moves_both_nodes_to_dummy() {
    session::run(
        "c2_stream_group_moves_both_nodes_to_dummy",
        Fixture::Clock {
            source_group: false,
        },
        |session| {
            let (capture, program, delivered_age) = engine_capture("cerastream-test-source");
            capture.play();
            program.play();
            session.graph.wait_running();
            let drivers = session.graph.drivers();
            let follows = drivers.both_dummy();
            println!("C2 {}: {drivers:?}", if follows { "PASS" } else { "FAIL" });
            assert!(
                follows,
                "stream grouping changed; revisit the recorded C2 verdict"
            );
            let age = delivered_age
                .recv_timeout(Duration::from_secs(2))
                .expect("the native PipeWire quantum must cross the real engine bridge");
            println!("C2 native capture delivered_age_ms={}", age.mseconds());
            assert!(age <= gst::ClockTime::from_mseconds(100));
            // The first buffer can predate the program's base time. Check a
            // running quantum after pw-top, not that clipped first timestamp.
            let age = delivered_age.recv_timeout(Duration::from_secs(2)).unwrap();
            let input = program.0.by_name("program-capture").unwrap();
            let mut query = gst::query::Latency::new();
            let source = capture.0.by_name("native-source").unwrap();
            assert!(source.query(&mut query));
            let (_, reported, _) = query.result();
            println!("C2 reported native latency={reported}");
            assert!(input.query(&mut query));
            let (live, minimum, _) = query.result();
            println!("C2 running age={age}, program latency={minimum}");
            assert!(live);
            assert!(minimum >= reported);
            assert!(minimum > gst::ClockTime::ZERO);
            assert!(age >= minimum / 2);
            drop(program);
            drop(capture);
        },
    );
}

#[test]
fn c3_delayed_program_receives_one_second_old_audio() {
    session::run(
        "c3_delayed_program_receives_one_second_old_audio",
        Fixture::Clock {
            source_group: false,
        },
        |_| handover::characterize(),
    );
}

#[test]
fn engine_meter_capture_follows_dummy_driver() {
    session::run(
        "engine_meter_capture_follows_dummy_driver",
        Fixture::Clock {
            source_group: false,
        },
        |session| {
            gst::init().expect("GStreamer");
            let spec = build_meter_sidecar_spec_with_backend(
                AudioBackend::Pipewire,
                "cerastream-test-source",
            );
            let graph = RealizedGraph::realize(&spec).expect("real meter graph");
            let pipeline = Pipeline(graph.pipeline().clone());
            pipeline
                .0
                .by_name("meter_alsasrc")
                .unwrap()
                .set_property("client-name", "cerastream-test-stream");
            pipeline.play();
            session.graph.wait_running();
            let drivers = session.graph.drivers();
            println!("C2 meter: {drivers:?}");
            assert!(
                drivers.both_dummy(),
                "engine meter must follow Dummy-Driver"
            );
            drop(pipeline);
        },
    );
}

#[test]
fn delayed_program_discards_stale_preroll_and_preserves_capture_pts() {
    handover::reject_stale_preroll();
}

#[test]
fn c4_source_group_moves_both_nodes_to_dummy() {
    session::run(
        "c4_source_group_moves_both_nodes_to_dummy",
        Fixture::Clock { source_group: true },
        |session| {
            let pipeline = capture();
            session.graph.wait_running();
            let drivers = session.graph.drivers();
            let follows = drivers.both_dummy();
            println!("C4 {}: {drivers:?}", if follows { "PASS" } else { "FAIL" });
            assert!(
                follows,
                "source grouping changed; revisit the recorded C4 verdict"
            );
            drop(pipeline);
        },
    );
}

pub struct Pipeline(pub gst::Pipeline);

impl Pipeline {
    pub fn play(&self) {
        self.0.set_state(gst::State::Playing).expect("PLAYING");
        let (result, state, _) = self.0.state(gst::ClockTime::from_seconds(5));
        result.expect("bounded state-changed wait");
        assert_eq!(state, gst::State::Playing);
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.0.set_state(gst::State::Null).expect("NULL");
        let (result, state, _) = self.0.state(gst::ClockTime::from_seconds(5));
        result.expect("bounded NULL wait");
        assert_eq!(state, gst::State::Null);
        println!("CLEANUP GStreamer pipeline NULL");
    }
}

fn capture() -> Pipeline {
    gst::init().expect("GStreamer");
    let pipeline = Pipeline(gst::Pipeline::new());
    let source = gst::ElementFactory::make("pipewiresrc")
        .property("target-object", "cerastream-test-source")
        .property("client-name", "cerastream-test-stream")
        .build()
        .expect("pipewiresrc");
    let filter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            "audio/x-raw,format=F32LE,rate=48000,channels=2"
                .parse::<gst::Caps>()
                .unwrap(),
        )
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.0.add_many([&source, &filter, &sink]).unwrap();
    gst::Element::link_many([&source, &filter, &sink]).unwrap();
    pipeline.play();
    pipeline
}

fn engine_capture(target: &str) -> (Pipeline, Pipeline, mpsc::Receiver<gst::ClockTime>) {
    gst::init().expect("GStreamer");
    let program = Pipeline(gst::Pipeline::new());
    audio_bridge::fix_clock(&program.0);
    let input = audio_bridge::program_source(&program.0, "program-capture").unwrap();
    let sink = gstreamer_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .max_buffers(2)
        .drop(true)
        .build();
    let (send, delivered_age) = mpsc::sync_channel(1);
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let age = sink
                    .current_running_time()
                    .unwrap()
                    .saturating_sub(sample.buffer().unwrap().pts().unwrap());
                // pw-top may block the reader; retain delivery age, not queued PCM.
                let _ = send.try_send(age);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    program.0.add_many([&input, sink.upcast_ref()]).unwrap();
    input.link(&sink).unwrap();
    let capture = Pipeline(gst::Pipeline::new());
    let source = gst::ElementFactory::make("pipewiresrc")
        .name("native-source")
        .property("client-name", "cerastream-test-stream")
        .build()
        .unwrap();
    apply_properties(
        &source,
        &audio_capture_source(AudioBackend::Pipewire, target),
    )
    .unwrap();
    audio_bridge::attach_capture(&capture.0, &source, &input).unwrap();
    (capture, program, delivered_age)
}
