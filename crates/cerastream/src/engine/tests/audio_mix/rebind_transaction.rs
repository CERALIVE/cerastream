//! What a re-bind adds to the running program and who takes it out again.
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cerastream_core::sources::DeviceRegistry;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::SwitchAudioResult;
use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::json;

use super::super::super::audio::ProgramAudioBranch;
use super::super::{card, harness::*};
use super::live_harness::Live;
use super::rebind::{always_audible, encoder_window, source_and_mic};
use super::rebind_guards::{poll_once, reached, refused_with, stall_encoder, subscribe};

const STEPS: [&str; 6] = [
    "admitted", "opened", "swapped", "draining", "drained", "closing",
];

also_on_pipewire!(
    audio_mix_rebind_of_a_lone_silent_source_keeps_the_program_clock,
    audio_mix_rebind_of_a_long_delayed_leg_brings_the_camera_in,
    audio_mix_failed_open_takes_out_only_what_it_added,
    audio_mix_failed_start_takes_out_only_what_it_added,
    audio_mix_mic_recovery_at_every_step_of_a_rebind_keeps_the_mic,
    audio_mix_rebind_hears_a_capture_whose_segment_crosses_its_branch_request,
    audio_mix_failed_open_queued_at_every_step_keeps_the_first_rebind,
    audio_mix_rebind_behind_a_full_leg_queue_is_refused_by_its_own_token,
    audio_mix_next_rebind_waits_for_the_first_to_commit,
    audio_mix_rebind_commits_and_announces_under_the_engine_lock,
    audio_mix_network_source_leg_takes_embedded_audio_back_after_a_rebuild,
    audio_mix_drain_leaves_no_probe_behind,
);

fn playing() -> Live {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 500), 440.0) > -30.0);
    live
}

/// Track 1 carries the tone within five seconds.
fn heard(live: &Live, frequency: f64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while tone_db(&live.h.next_second(1, deadline), frequency) <= -30.0 {
        assert!(Instant::now() < deadline, "{what}: never heard");
    }
}

/// What the actuator does when this card drops and comes back.
fn recover(
    branch: &parking_lot::Mutex<ProgramAudioBranch>,
    registry: &std::sync::Mutex<DeviceRegistry>,
    id: &str,
) {
    let selection = format!("hw:CARD={id}");
    for present in [false, true] {
        let mut registry = registry.lock().unwrap();
        let now = Instant::now();
        if present {
            registry.observe_added(card(id), now);
        } else {
            registry.observe_removed(&selection, now);
        }
        registry.flush(now);
        // Match the actuator's registry -> branch order.
        branch.lock().observed_healthy(&registry);
    }
    branch.lock().rebuild().unwrap();
}

/// Recovers the mic of `live` when called.
fn mic_recovery(live: &Live) -> impl Fn() + Send + Sync + 'static {
    let branches = live.h.mix.device_branches();
    let (_, mic) = branches
        .into_iter()
        .find(|(_, branch)| branch.lock().device() == "hw:CARD=B")
        .unwrap();
    let registry = live.h.engine.device_registry();
    move || recover(&mic, &registry, "B")
}

/// Re-binds the Source leg as another client, on a thread of its own.
pub fn switch_source(
    engine: &super::super::Engine,
    device: &str,
) -> Result<SwitchAudioResult, EngineError> {
    let params = json!({"audio_input_id": device, "input_id": "source"});
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(engine.switch_audio(serde_json::from_value(params).unwrap()))
}

fn switches(events: &mut super::rebind_guards::Events) -> usize {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter(|envelope| matches!(envelope.params, Event::Switch { .. }))
        .count()
}

#[tokio::test]
async fn audio_mix_rebind_of_a_lone_silent_source_keeps_the_program_clock() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "silent-source", "silent": true, "tracks": [1]}
    ]}));
    absent(&live.h.window(1, 200, 2200), 440.0, "before its re-bind");
    let clock = || {
        let pipeline = &live.h.pipeline;
        (
            pipeline.base_time(),
            pipeline.start_time(),
            pipeline.clock(),
        )
    };
    let (before, ran) = (clock(), live.h.running_ns());
    let reply = live.rebind("silent-source", "hw:CARD=A").await.unwrap();
    assert_eq!(reply.bound_device.as_deref(), Some("hw:CARD=A"));
    assert!(clock() == before, "a re-bind moved the program's clock");
    let rebound = live.h.running_ns();
    assert!(rebound >= ran, "running time went back: {ran} to {rebound}");
    heard(&live, 440.0, "the camera");
    // From zero the failover companion would replay the whole program so far.
    let companion = live
        .h
        .capture_bin(0)
        .children()
        .into_iter()
        .find(|e| e.find_property("wave").is_some() && !e.name().starts_with("test_"))
        .expect("the capture's silence companion");
    let offset = u64::try_from(companion.property::<i64>("timestamp-offset")).unwrap();
    assert!((ran..=rebound).contains(&offset), "{offset}");
    live.rebind("silent-source", "silence").await.unwrap();
    assert!(clock() == before, "a re-bind moved the program's clock");
    let replied = live.h.running_ns() / 1_000_000;
    absent(
        &live.h.window(1, replied, replied + 1000),
        440.0,
        "silenced again",
    );
    live.same_pipeline();
}

/// A capture joining a leg must not wait for what the leg's delay holds back: for that long
/// a PipeWire bridge drops its samples and its leg fails over.
#[tokio::test]
async fn audio_mix_rebind_of_a_long_delayed_leg_brings_the_camera_in() {
    let audio = json!({"inputs": [
        {"input_id": "hw:CARD=B", "tracks": [1]},
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1], "delay_ms": 1500}
    ]});
    let live = Live::on(Harness::delayed_camera(audio.clone()), audio);
    let before = live.h.window(1, 2000, 3000);
    assert!(tone_db(&before, 440.0) > -30.0, "Start's delayed camera");
    let volume = live.h.pipeline.by_name("a_in_vol_1").unwrap();
    let mut timing = live.h.trace_delayed_rebind();
    live.rebind("source", "hw:CARD=C").await.unwrap();
    timing.replied();
    let (tx, taken) = mpsc::channel();
    volume
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let buffer = info.buffer().unwrap();
            let _ = tx.send(buffer.duration().unwrap().nseconds());
            gst::PadProbeReturn::Ok
        });
    let since = live.h.running_ns();
    heard(&live, 660.0, "the new camera");
    let heard_at = live.h.running_ns();
    let (took, span) = (taken.try_iter().sum::<u64>(), heard_at - since);
    assert!(took + 300_000_000 > span, "took {took} of {span} ns");
    assert_eq!(live.h.mix.active_ids(), ["hw:CARD=B", "hw:CARD=C"]);
    let to = heard_at / 1_000_000;
    always_audible(
        timing.window(&live.h, to, to + 1000),
        660.0,
        "the new camera",
    );
    let clock = live.h.pipeline.clock().unwrap();
    let paced = clock
        .downcast_ref::<FixtureClock>()
        .expect("the program left the fixture's private clock");
    assert!(!paced.gave_up(), "the leg's sound stood still for a second");
    for card in ["B", "C"] {
        assert_eq!(live.h.sources(card)[0].clock().as_ref(), Some(&clock));
    }
    if on_pipewire() {
        let receiver = live
            .h
            .capture_bin(1)
            .children()
            .into_iter()
            .find(|element| element.name().starts_with("cerastream-program-audio-"))
            .unwrap();
        assert_eq!(
            timing.hooked(),
            [
                live.h.sources("C")[0].name().to_string(),
                receiver.name().to_string()
            ],
            "the trace must follow the new camera's own capture and receiver"
        );
    }
    live.same_pipeline();
}

/// The open is refused (D) or the capture will not run (E), while the mic recovers and
/// another part of the engine adds an element of its own.
#[tokio::test]
async fn audio_mix_failed_open_takes_out_only_what_it_added() {
    failed_attempt_takes_out_only_what_it_added("D").await;
}

#[tokio::test]
async fn audio_mix_failed_start_takes_out_only_what_it_added() {
    failed_attempt_takes_out_only_what_it_added("E").await;
}

async fn failed_attempt_takes_out_only_what_it_added(card: &str) {
    let device = format!("hw:CARD={card}");
    // ALSA E fails at program-bin startup; PipeWire E fails starting the
    // separate capture bridge while building the detached program bin.
    let published = card == "E" && !on_pipewire();
    let live = playing();
    let one = live.h.encoder_input(1);
    let recovery = mic_recovery(&live);
    let count = || live.h.pipeline.iterate_recurse().into_iter().count();
    let before = count();
    let (opening, let_open) = if published {
        live.h.mix.hold_at("starting-capture")
    } else {
        let (entered, opening) = tokio::sync::oneshot::channel();
        let (let_open, held) = mpsc::channel();
        live.h.on_source_open(card, move || {
            entered.send(()).unwrap();
            let _ = held.recv();
        });
        (opening, let_open)
    };
    let mut request = Box::pin(live.rebind("source", &device));
    assert!(!poll_once(request.as_mut()));
    reached(opening).await;
    assert_eq!(live.h.pipeline.by_name("a_cap_2").is_some(), published);
    recovery();
    let foreign = gst::ElementFactory::make("identity")
        .name("foreign")
        .build()
        .unwrap();
    live.h.pipeline.add(&foreign).unwrap();
    eprintln!(
        "{device}: foreign element added during open (program capture published={published})"
    );
    drop(let_open);
    let error = request.await.unwrap_err();
    assert!(
        refused_with(&error, "audio-device-unavailable"),
        "{device}: {error:?}"
    );
    assert!(
        live.h.pipeline.by_name("foreign").as_ref() == Some(&foreign),
        "{device}: the failed open took out what others added"
    );
    assert_eq!(count(), before + 1, "{device}: elements");
    assert_eq!(live.bound("source").await, "hw:CARD=A", "{device}");
    let mut capturing = live.h.capturing();
    capturing.retain(|name| !name.starts_with("test_A_") && !name.starts_with("test_B_"));
    assert_eq!(capturing, Vec::<String>::new(), "{device}: still open");
    assert_eq!((live.h.captures("A"), live.h.captures("B")), (1, 1));
    let now = live.h.running_ns();
    let mic = encoder_window(&one, now + 300_000_000, now + 1_300_000_000);
    assert!(tone_db(&mic, 1000.0) > -30.0, "{device}: the mic went");
    assert!(tone_db(&mic, 440.0) > -30.0, "{device}: Source went");
}

#[tokio::test]
async fn audio_mix_mic_recovery_at_every_step_of_a_rebind_keeps_the_mic() {
    for step in STEPS {
        let live = playing();
        let recovery = mic_recovery(&live);
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(at_step).await;
        recovery();
        drop(release);
        request.await.unwrap();
        assert_eq!(
            (
                live.h.captures("A"),
                live.h.captures("B"),
                live.h.captures("C")
            ),
            (0, 1, 1),
            "{step}"
        );
        heard(&live, 1000.0, step);
        heard(&live, 660.0, step);
        live.same_pipeline();
    }
}

/// The new capture's segment reaches its tee while the leg's branch is being added: after the
/// branch copied the events the tee already had, and before the tee can forward it there.
#[tokio::test]
async fn audio_mix_rebind_hears_a_capture_whose_segment_crosses_its_branch_request() {
    const WAIT: Duration = Duration::from_secs(5);
    let live = playing();
    let (starting, start) = live.h.mix.hold_at("starting-capture");
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(starting).await;
    let tee = live.h.pipeline.by_name("a_cap_tee_2").unwrap();
    let sink = tee.static_pad("sink").unwrap();
    let (copied, branch_copied) = mpsc::channel();
    let (passed, segment_passed) = mpsc::channel();
    let (crossed, crossing) = mpsc::channel();
    // The hooks run on several threads, so GStreamer wants what they own to be `Sync`.
    let branch_copied = std::sync::Mutex::new(branch_copied);
    let segment_passed = std::sync::Mutex::new(segment_passed);
    sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if info.event().unwrap().type_() != gst::EventType::Segment {
            return gst::PadProbeReturn::Ok;
        }
        let _ = branch_copied.lock().unwrap().recv_timeout(WAIT);
        gst::PadProbeReturn::Remove
    });
    sink.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let _ = passed.send(());
        gst::PadProbeReturn::Remove
    });
    // GStreamer has no other hook between a tee copying its events to a new branch and
    // adding that branch.
    let adding = gst::log::add_log_function(move |_, _, _, function, _, object, _| {
        if function.as_str() == "gst_element_add_pad"
            && object.is_some_and(|object| object.to_string().contains("a_cap_tee_2"))
        {
            let _ = copied.send(());
            let _ = crossed.send(segment_passed.lock().unwrap().recv_timeout(WAIT).is_ok());
        }
    });
    gst::log::set_threshold_for_name("GST_ELEMENT_PADS", gst::DebugLevel::Info);
    drop(start);
    let outcome = request.await;
    gst::log::unset_threshold_for_name("GST_ELEMENT_PADS");
    gst::log::remove_log_function(adding);
    outcome.unwrap();
    assert_eq!(crossing.try_recv(), Ok(true), "the segment never crossed");
    heard(&live, 660.0, "the new camera");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_failed_open_queued_at_every_step_keeps_the_first_rebind() {
    for step in STEPS {
        let live = playing();
        let mut events = subscribe(&live);
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut first = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(first.as_mut()));
        reached(at_step).await;
        let mut second = Box::pin(live.rebind("source", "hw:CARD=D"));
        assert!(!poll_once(second.as_mut()), "{step}");
        drop(release);
        let (first, second) = tokio::join!(first, second);
        first.unwrap();
        let error = second.unwrap_err();
        assert!(
            refused_with(&error, "audio-device-unavailable"),
            "{error:?}"
        );
        assert_eq!(live.bound("source").await, "hw:CARD=C", "{step}");
        assert_eq!(switches(&mut events), 1, "{step}");
        assert_eq!((live.h.captures("A"), live.h.captures("C")), (0, 1));
        heard(&live, 660.0, step);
    }
}

/// A slow client reads its answer late: no later re-bind commits before its own does.
#[tokio::test]
async fn audio_mix_next_rebind_waits_for_the_first_to_commit() {
    let live = playing();
    let (finished, release) = live.h.mix.hold_at("finished");
    let mut first = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(first.as_mut()));
    reached(finished).await;
    drop(release);
    let mut second = Box::pin(live.rebind("source", "silence"));
    tokio::time::timeout(Duration::from_secs(2), second.as_mut())
        .await
        .expect_err("a later re-bind overtook the first one's commit");
    first.await.unwrap();
    second.await.unwrap();
    assert_eq!(live.bound("source").await, "silence");
    let saved = live.h.engine.inner.lock().current_params.clone().unwrap();
    let source = saved.audio.unwrap().inputs.unwrap().remove(0);
    assert_eq!((source.silent, source.device), (Some(true), None));
}

#[tokio::test]
async fn audio_mix_rebind_behind_a_full_leg_queue_is_refused_by_its_own_token() {
    let live = playing();
    let (full_tx, full) = mpsc::channel();
    let queue = live.h.pipeline.by_name("a_in_queue_0_1").unwrap();
    queue.connect("overrun", false, move |_| {
        let _ = full_tx.send(());
        None
    });
    let (encoder, stall) = stall_encoder(&live);
    full.recv_timeout(Duration::from_secs(10))
        .expect("the leg's queue fills");
    let outcome = live.rebind("source", "hw:CARD=C").await;
    encoder.remove_probe(stall);
    let error = outcome.unwrap_err();
    assert!(refused_with(&error, "audio-mix-drain-timeout"), "{error:?}");
    drop(live.h.mix.hold_turn().await);
    assert_eq!(live.bound("source").await, "hw:CARD=A");
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (1, 0));
    heard(&live, 440.0, "the kept camera");
    live.rebind("source", "hw:CARD=C").await.unwrap();
    heard(&live, 660.0, "the next re-bind");
}

#[test]
fn audio_mix_rebind_commits_and_announces_under_the_engine_lock() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _context = runtime.enter();
    let live = playing();
    let mut events = subscribe(&live);
    let (announcing, release) = live.h.mix.hold_at("announcing");
    let engine = &live.h.engine;
    std::thread::scope(|scope| {
        let client = scope.spawn(|| switch_source(engine, "hw:CARD=C"));
        runtime.block_on(reached(announcing));
        let held = engine.inner.try_lock().is_none();
        let unheard = switches(&mut events);
        drop(release);
        client.join().unwrap().unwrap();
        assert!(
            held,
            "the engine lock is free between the check and the event"
        );
        assert_eq!(unheard, 0, "held before its event");
    });
    assert_eq!(switches(&mut events), 1);
}

#[tokio::test]
async fn audio_mix_network_source_leg_takes_embedded_audio_back_after_a_rebuild() {
    for silenced in [
        json!({"input_id": "source", "silent": true, "tracks": [1]}),
        json!({"input_id": "source", "device": "hw:CARD=A", "tracks": [1]}),
        json!({"input_id": "silent-source", "silent": true, "tracks": [1]}),
        json!({"input_id": "embedded", "silent": true, "tracks": [1]}),
    ] {
        let leg = silenced["input_id"].as_str().unwrap().to_string();
        let audio = json!({"inputs": [
            silenced, {"input_id": "hw:CARD=B", "tracks": [2]}
        ]});
        assert!(
            super::super::super::network::network_embedded_audio_enabled(
                &cerastream_core::sources::InputKind::SrtIngest { port: 9000 },
                Some(&serde_json::from_value(audio.clone()).unwrap())
            ),
            "{leg}: the network source's audio is routed to the mix"
        );
        // What the next build runs after this leg was silenced for another picture.
        let live = Live::network(audio);
        assert!(goertzel(&live.h.window(2, 200, 500), 1000.0) > -30.0);
        live.h.attach_embedded_tone();
        live.rebind(&leg, "embedded").await.unwrap();
        assert_eq!(live.bound(&leg).await, "embedded");
        heard(&live, 1000.0, "embedded audio");
        live.rebind(&leg, "silence").await.unwrap();
        live.rebind(&leg, "embedded").await.unwrap();
        heard(&live, 1000.0, "embedded audio again");
        live.same_pipeline();
    }
    // Without a network source there is none to go back to.
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "silent": true, "tracks": [1]}
    ]}));
    let refused = live.rebind("source", "embedded").await.unwrap_err();
    assert!(matches!(&refused, EngineError::AudioDeviceNotFound(id) if id == "embedded"));
}

/// Its probes ask the encoder input which buffers passed, and must not stay there.
#[tokio::test]
async fn audio_mix_drain_leaves_no_probe_behind() {
    let live = playing();
    let owners = live.h.mix.fence_owners();
    live.rebind("source", "hw:CARD=C").await.unwrap();
    assert_eq!(live.h.mix.fence_owners(), owners, "a drain probe is left");
    let (encoder, stall) = stall_encoder(&live);
    live.rebind("source", "hw:CARD=A").await.unwrap_err();
    encoder.remove_probe(stall);
    drop(live.h.mix.hold_turn().await);
    assert_eq!(
        live.h.mix.fence_owners(),
        owners,
        "refused: a probe is left"
    );
}
