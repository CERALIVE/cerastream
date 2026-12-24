//! Card recovery during session audio construction may only add a successful retry.
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use cerastream_core::config::AudioBackend;
use cerastream_core::graph::ElementSpec;
use cerastream_core::sources::PipeWireNodeIdentity;
use cerastream_ipc::messages::AudioConfig;
use gstreamer as gst;

use super::super::audio::{resolve_with_reprobe, Reprobe};
use super::super::audio_mix::ProgramAudioBuild;
use super::super::capture_resilience::StartOrigin;
use super::*;

const CARDS: &str = " 0 [A              ]: generic - A\n 7 [Capture_1      ]: generic - Capture\n";
const LISTED: &str = "hw:CARD=A";
const UNLISTED: &str = "hw:CARD=Capture_1";
const TARGET: &str = "alsa_input.recovered";

#[derive(Clone, Copy, PartialEq)]
enum Recovery {
    /// No kernel card or helper: exactly the path that existed before recovery.
    Unavailable,
    Fails,
    PublishesNode,
}

#[derive(Debug, PartialEq)]
struct Outcome {
    active_legs: Result<Vec<String>, String>,
    opened_with_budget: Vec<(String, bool)>,
}

struct HelperDir(PathBuf);

impl HelperDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cerastream-session-reprobe-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        std::fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }
}

impl Drop for HelperDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn build(input: &str, origin: StartOrigin, recovery: Recovery) -> (Outcome, usize) {
    let engine = engine();
    let helper = HelperDir::new();
    let helper_path = helper.0.join("helper");
    let pipeline = gst::Pipeline::new();
    let _stop = PipelineStop(pipeline.clone());
    let mux = gst::ElementFactory::make("mpegtsmux").build().unwrap();
    pipeline.add(&mux).unwrap();
    let audio: AudioConfig = serde_json::from_value(json!({
        "codec": "opus",
        "inputs": [{"input_id": input, "tracks": [1]}]
    }))
    .unwrap();
    let calls = Cell::new(0);
    let runner = |_: &Path, _: &str, _: Duration| {
        calls.set(calls.get() + 1);
        if recovery != Recovery::PublishesNode {
            return Err(std::io::Error::other("refused"));
        }
        let now = Instant::now();
        let mut registry = engine.device_registry.lock().unwrap();
        registry.observe_added(
            DiscoveredDevice::audio("Recovered", input).with_pipewire_node(PipeWireNodeIdentity {
                node_name: Some(TARGET.into()),
                alsa_card_id: Some("Capture_1".into()),
                ..PipeWireNodeIdentity::default()
            }),
            now,
        );
        registry.flush(now);
        Ok(())
    };
    let reprobe = Reprobe {
        cards: CARDS,
        helper: &helper_path,
        runner: &runner,
        deadline: Instant::now() + Duration::from_secs(1),
    };
    let recover = |input_id: &str| {
        (recovery != Recovery::Unavailable)
            .then(|| resolve_with_reprobe(input_id, &engine.device_registry, &reprobe))
    };
    let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&opened);
    let open = Arc::new(
        move |_: &ElementSpec, target: &str, budget: Option<Duration>| {
            log.lock()
                .unwrap()
                .push((target.to_string(), budget.is_some()));
            Ok(tone(400.0))
        },
    );

    let active_legs = engine
        .build_session_audio_with(
            ProgramAudioBuild {
                pipeline: &pipeline,
                mux: &mux,
                audio: Some(&audio),
                is_network: false,
                backend: AudioBackend::Pipewire,
                origin,
                bound: None,
                safety: &crate::engine::audio::AudioSafety::default(),
            },
            &recover,
            open,
        )
        .map(|audio| audio.mix.expect("inputs build a mix").active_ids())
        .map_err(|error| error.to_string());
    let opened_with_budget = opened.lock().unwrap().clone();
    (
        Outcome {
            active_legs,
            opened_with_budget,
        },
        calls.get(),
    )
}

#[test]
fn internal_start_keeps_the_lost_source_fallback_when_recovery_fails() {
    let (control, control_calls) = build(UNLISTED, StartOrigin::Internal, Recovery::Unavailable);
    assert_eq!(control.active_legs, Ok(vec!["silence".to_string()]));
    assert!(control.opened_with_budget.is_empty());
    assert_eq!(control_calls, 0);

    let (outcome, calls) = build(UNLISTED, StartOrigin::Internal, Recovery::Fails);

    assert_eq!(calls, 1);
    assert_eq!(outcome, control);
}

#[test]
fn a_recovered_node_is_resolved_and_opened_within_the_recovery_budget() {
    for origin in [StartOrigin::Internal, StartOrigin::Operator] {
        let (outcome, calls) = build(UNLISTED, origin, Recovery::PublishesNode);

        assert_eq!(calls, 1);
        assert_eq!(outcome.active_legs, Ok(vec![UNLISTED.to_string()]));
        assert_eq!(outcome.opened_with_budget, vec![(TARGET.to_string(), true)]);
    }
}

#[test]
fn operator_start_keeps_its_typed_error_when_recovery_fails() {
    for input in [LISTED, UNLISTED] {
        let (control, _) = build(input, StartOrigin::Operator, Recovery::Unavailable);
        assert!(control.active_legs.is_err(), "{input}: {control:?}");

        let (outcome, calls) = build(input, StartOrigin::Operator, Recovery::Fails);

        assert_eq!(calls, 1, "{input}");
        assert_eq!(outcome, control, "{input}");
    }
}
