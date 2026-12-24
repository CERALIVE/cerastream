//! A program level names a card only when that card alone carried the audio it measured.
use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use cerastream_core::preview::AudioLevel;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::events::{AudioInputLevel, Event, MeterOwner, MeterUnavailableReason};
use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::{json, Value};

use super::super::super::PROGRAM_LEVEL_ELEMENT;
use super::super::{card as card_row, harness::*};
use super::live_harness::Live;
use super::rebind::source_and_mic;
use super::rebind_guards::{poll_once, reached, refused_with, stall_encoder, subscribe, Events};

struct HeldProgramLevels {
    rx: mpsc::Receiver<gst::Message>,
    tick: Cell<Instant>,
}

/// Program level messages, kept from the bus so a test decides when each is noted.
fn program_levels(live: &Live) -> HeldProgramLevels {
    let (stop, thread) = {
        let mut inner = live.h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        (session.bus_stop.clone(), session.bus_thread.take())
    };
    stop.store(true, Ordering::Release);
    thread.unwrap().join().unwrap();
    live.h.engine.streaming_levels.take();
    let bus = live.h.pipeline.bus().unwrap();
    bus.unset_sync_handler();
    let (tx, levels) = mpsc::channel();
    bus.set_sync_handler(move |_, message| {
        let program = message
            .src()
            .is_some_and(|source| source.name() == PROGRAM_LEVEL_ELEMENT)
            && message
                .structure()
                .is_some_and(|structure| structure.name() == "level");
        if program {
            let _ = tx.send(message.clone());
        }
        gst::BusSyncReply::Drop
    });
    HeldProgramLevels {
        rx: levels,
        tick: Cell::new(Instant::now()),
    }
}

/// The first program level measured from `from` on.
fn measured_from(levels: &HeldProgramLevels, from: u64) -> gst::Message {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = levels
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("program levels keep coming");
        let start: u64 = message.structure().unwrap().get("running-time").unwrap();
        if start >= from {
            return message;
        }
    }
}

also_on_pipewire!(
    audio_mix_rebind_between_a_level_and_its_card_names_no_card,
    audio_mix_late_program_level_never_takes_the_next_card,
    audio_mix_refused_rebind_names_no_card_until_the_next_one,
    audio_mix_level_of_another_graph_is_not_published,
    audio_mix_program_level_names_no_card_the_first_track_does_not_carry,
    audio_mix_level_read_before_its_mix_was_retired_is_not_published,
    audio_mix_program_level_names_no_card_of_a_muted_leg,
    audio_mix_program_level_of_two_legs_names_neither,
    audio_mix_program_level_of_a_shared_card_follows_the_leg_that_feeds_it,
    audio_mix_program_level_names_a_delayed_leg_only_once_it_is_heard,
    audio_mix_program_level_names_no_card_while_it_is_failed_over,
    audio_mix_program_level_requires_a_continuous_run_of_the_selected_card,
);

fn published(events: &mut Events) -> Vec<Value> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter(|envelope| matches!(envelope.params, Event::AudioLevel { .. }))
        .map(|envelope| serde_json::to_value(&envelope.params).unwrap())
        .collect()
}

/// The first card the meter names for a level measured from `from` on, and that level; a
/// level before it names none.
fn named_from(
    live: &Live,
    events: &mut Events,
    levels: &HeldProgramLevels,
    from: u64,
) -> (Value, gst::Message) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = measured_from(levels, from);
        let card = card_of(live, events, levels, &message);
        if card != json!(null) {
            return (card, message);
        }
        assert!(Instant::now() < deadline, "no card was ever named");
    }
}

/// The card the meter names when `message` is the level it reads.
fn card_of(
    live: &Live,
    events: &mut Events,
    levels: &HeldProgramLevels,
    message: &gst::Message,
) -> Value {
    let engine = &live.h.engine;
    engine.streaming_levels.note_message(message);
    // Hold the real samples, not the engine's publication interval.
    let now = levels.tick.get() + Duration::from_millis(100);
    levels.tick.set(now);
    engine.advance_audio_meter(engine.streaming_levels.take(), now);
    let [event] = published(events).try_into().unwrap();
    event["source"]["identity"].clone()
}

fn device_first() -> Value {
    json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]})
}

#[test]
fn audio_mix_rebind_between_a_level_and_its_card_names_no_card() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _context = runtime.enter();
    let live = Live::new(device_first());
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (engine, tap) = (&live.h.engine, &live.h.engine.streaming_levels);
    tap.note_message(&measured_from(&levels, live.h.running_ns()));
    let (entered, resume) = tap.gate_next_read();
    thread::scope(|scope| {
        scope.spawn(|| engine.audio_meter_tick());
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the tick reads its level");
        runtime
            .block_on(live.rebind("hw:CARD=A", "silence"))
            .unwrap();
        tap.note_message(&measured_from(&levels, live.h.running_ns()));
        resume.send(()).unwrap();
    });
    let [event] = published(&mut events).try_into().unwrap();
    assert_eq!(event["source"]["identity"], json!(null), "{event}");
}

#[tokio::test]
async fn audio_mix_late_program_level_never_takes_the_next_card() {
    let live = Live::new(device_first());
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (card, first) = named_from(&live, &mut events, &levels, 0);
    assert_eq!(card, json!("card:A"));
    live.rebind("hw:CARD=A", "hw:CARD=B").await.unwrap();
    let replied = live.h.running_ns();
    assert_eq!(
        card_of(&live, &mut events, &levels, &first),
        json!(null),
        "measured on the previous card"
    );
    let (card, _) = named_from(&live, &mut events, &levels, replied);
    assert_eq!(card, json!("card:B"));
}

#[tokio::test]
async fn audio_mix_refused_rebind_names_no_card_until_the_next_one() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (encoder, stall) = stall_encoder(&live);
    let (draining, release) = live.h.mix.hold_at("draining");
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(draining).await;
    let swapped = live.h.running_ns();
    drop(release);
    let outcome = request.await;
    encoder.remove_probe(stall);
    assert!(refused_with(
        &outcome.unwrap_err(),
        "audio-mix-drain-timeout"
    ));
    drop(live.h.mix.hold_turn().await);
    let refused = measured_from(&levels, swapped);
    let from = swapped / 1_000_000;
    assert!(
        goertzel(&live.h.window(1, from, from + 200), 600.0) > -30.0,
        "that level measured the refused camera"
    );
    assert_eq!(card_of(&live, &mut events, &levels, &refused), json!(null));
    live.rebind("source", "hw:CARD=C").await.unwrap();
    let replied = live.h.running_ns();
    let (card, _) = named_from(&live, &mut events, &levels, replied);
    assert_eq!(card, json!("card:C"));
}

#[tokio::test]
async fn audio_mix_level_of_another_graph_is_not_published() {
    let live = Live::new(device_first());
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let levels = program_levels(&live);
    let other = measured_from(&levels, 0);
    let mut events = subscribe(&live);
    // The level of a session that mixed nothing, read while a mix runs.
    live.h.engine.streaming_levels.configure(None);
    live.h.engine.streaming_levels.note_message(&other);
    live.h.engine.audio_meter_tick();
    assert_eq!(published(&mut events), Vec::<Value>::new());
}

#[tokio::test]
async fn audio_mix_program_level_names_no_card_the_first_track_does_not_carry() {
    for same_card in [false, true] {
        let track_one = if same_card { "hw:CARD=A" } else { "hw:CARD=B" };
        let live = Live::new(json!({"inputs": [
            {"input_id": "source", "device": "hw:CARD=A", "tracks": [2]},
            {"input_id": track_one, "tracks": [1]}
        ]}));
        let db = goertzel(&live.h.window(1, 200, 1200), 400.0);
        if same_card {
            assert!(
                db > -30.0,
                "the second leg carries the same card on Track 1"
            );
        } else {
            assert!(db < -30.0, "the first leg does not reach Track 1");
        }
        let levels = program_levels(&live);
        let mut events = subscribe(&live);
        let level = measured_from(&levels, live.h.running_ns());
        assert_eq!(card_of(&live, &mut events, &levels, &level), json!(null));
    }
}

/// A tick that has read its level is overtaken by what Stop, or Stop and the next Start,
/// does to the session under the engine lock.
#[test]
fn audio_mix_level_read_before_its_mix_was_retired_is_not_published() {
    for overtaken_by in ["stopping", "stopped", "another session"] {
        let live = Live::new(device_first());
        assert!(goertzel(&live.h.window(1, 200, 500), 400.0) > -30.0);
        let next = Harness::new(device_first());
        let levels = program_levels(&live);
        let mut events = subscribe(&live);
        let (engine, tap) = (&live.h.engine, &live.h.engine.streaming_levels);
        tap.note_message(&measured_from(&levels, 0));
        let (entered, resume) = tap.gate_next_read();
        let mut retired = thread::scope(|scope| {
            scope.spawn(|| engine.audio_meter_tick());
            entered
                .recv_timeout(Duration::from_secs(5))
                .expect("the tick reads its level");
            let mut inner = engine.inner.lock();
            let mut retired = None;
            if overtaken_by != "stopping" {
                retired = inner.session.take();
            }
            if overtaken_by == "another session" {
                inner.session = Some(next.session());
            } else {
                inner.state = cerastream_ipc::messages::StreamState::Stopping;
            }
            drop(inner);
            resume.send(()).unwrap();
            retired
        });
        if let Some(retired) = &mut retired {
            retired.teardown();
        }
        assert_eq!(
            published(&mut events),
            Vec::<Value>::new(),
            "{overtaken_by}"
        );
    }
}

/// No level measured over the next second names a card; more than one was measured.
fn never_named(live: &Live, events: &mut Events, levels: &HeldProgramLevels) {
    let from = live.h.running_ns();
    let mut read = 0;
    while live.h.running_ns() < from + 1_000_000_000 {
        let message = measured_from(levels, from);
        assert_eq!(card_of(live, events, levels, &message), json!(null));
        read += 1;
    }
    assert!(read > 1, "{read}");
}

#[tokio::test]
async fn audio_mix_program_level_names_no_card_of_a_muted_leg() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "mute": true, "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    let carried = live.h.window(1, 200, 1200);
    absent(&carried, 400.0, "the muted camera");
    assert!(tone_db(&carried, 1000.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    never_named(&live, &mut events, &levels);
    // The mic is muted and the camera is not: the camera is all Track 1 carries.
    live.update(json!([
        {"input_id": "hw:CARD=B", "mute": true}, {"input_id": "source", "mute": false}
    ]))
    .await;
    let unmuted = live.h.running_ns();
    let (card, _) = named_from(&live, &mut events, &levels, unmuted);
    assert_eq!(card, json!("card:A"));
    live.update(json!([{"input_id": "source", "mute": true}]))
        .await;
    never_named(&live, &mut events, &levels);
}

#[tokio::test]
async fn audio_mix_program_level_of_two_legs_names_neither() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    let carried = live.h.window(1, 200, 1200);
    assert!(tone_db(&carried, 400.0) > -30.0 && tone_db(&carried, 1000.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    never_named(&live, &mut events, &levels);
    // Muted, the mic is still on its way out for its delay; then the camera is alone.
    live.update(json!([{"input_id": "hw:CARD=B", "mute": true}]))
        .await;
    let (card, _) = named_from(&live, &mut events, &levels, 0);
    assert_eq!(card, json!("card:A"));
    live.rebind("hw:CARD=B", "silence").await.unwrap();
    live.update(json!([{"input_id": "hw:CARD=B", "mute": false}]))
        .await;
    let replied = live.h.running_ns();
    let (card, _) = named_from(&live, &mut events, &levels, replied);
    assert_eq!(card, json!("card:A"), "beside a silent leg");
}

/// Two legs on one card feed Track 1 once, through the leg whose id is the card.
#[tokio::test]
async fn audio_mix_program_level_of_a_shared_card_follows_the_leg_that_feeds_it() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=B", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert!(tone_db(&live.h.window(1, 200, 1200), 1000.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (card, _) = named_from(&live, &mut events, &levels, 0);
    assert_eq!(card, json!("card:B"));
    live.update(json!([{"input_id": "hw:CARD=B", "mute": true}]))
        .await;
    never_named(&live, &mut events, &levels);
}

/// A muted leg is heard until its delayed audio is out, an unmuted one only after its delay.
#[tokio::test]
async fn audio_mix_program_level_names_a_delayed_leg_only_once_it_is_heard() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1], "delay_ms": 1500}
    ]}));
    assert!(tone_db(&live.h.window(1, 1700, 2200), 1000.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    live.update(json!([{"input_id": "hw:CARD=B", "mute": true}]))
        .await;
    never_named(&live, &mut events, &levels);
    let (card, _) = named_from(&live, &mut events, &levels, 0);
    assert_eq!(card, json!("card:A"));
    // The delay opens a gap in the camera's own audio: none of it is heard for that long.
    live.update(json!([{"input_id": "hw:CARD=A", "delay_ms": 1500}]))
        .await;
    let delayed = live.h.running_ns();
    let (_, first) = named_from(&live, &mut events, &levels, delayed + 200_000_000);
    let start: u64 = first.structure().unwrap().get("running-time").unwrap();
    assert!(start >= delayed + 1_400_000_000, "{start} {delayed}");
}

#[tokio::test]
async fn audio_mix_program_level_names_no_card_while_it_is_failed_over() {
    let live = Live::new(device_first());
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (card, _) = named_from(&live, &mut events, &levels, 0);
    assert_eq!(card, json!("card:A"));
    let registry = live.h.engine.device_registry();
    let now = Instant::now();
    registry.lock().unwrap().observe_removed("hw:CARD=A", now);
    registry.lock().unwrap().flush(now);
    live.h.stop_source("A");
    // Starved first, then on its silence companion.
    let stopped = live.h.running_ns() + 200_000_000;
    let deadline = Instant::now() + Duration::from_secs(6);
    while live.h.mix.active_ids().contains(&"hw:CARD=A".to_string()) {
        assert_eq!(
            card_of(
                &live,
                &mut events,
                &levels,
                &measured_from(&levels, stopped)
            ),
            json!(null)
        );
        assert!(Instant::now() < deadline, "never failed over");
    }
    never_named(&live, &mut events, &levels);
    let now = Instant::now();
    registry.lock().unwrap().observe_added(card_row("A"), now);
    registry.lock().unwrap().flush(now);
    let deadline = Instant::now() + Duration::from_secs(12);
    while !live.h.mix.active_ids().contains(&"hw:CARD=A".to_string()) {
        assert_eq!(
            card_of(
                &live,
                &mut events,
                &levels,
                &measured_from(&levels, stopped)
            ),
            json!(null)
        );
        assert!(Instant::now() < deadline, "never recovered");
    }
    let recovered = live.h.running_ns();
    let (card, _) = named_from(&live, &mut events, &levels, recovered);
    assert_eq!(card, json!("card:A"));
}

#[tokio::test]
async fn audio_mix_program_level_requires_a_continuous_run_of_the_selected_card() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1]},
        {"input_id": "silent-source", "silent": true, "tracks": [1]}
    ]}));
    assert!(tone_db(&live.h.window(1, 200, 500), 400.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (card, _) = named_from(&live, &mut events, &levels, 200_000_000);
    assert_eq!(card, json!("card:A"));

    let (first_drop, dropped) = mpsc::sync_channel(1);
    let pad = live
        .h
        .pipeline
        .by_name("a_in_delay_0")
        .unwrap()
        .static_pad("src")
        .unwrap();
    let probe = pad
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let _ = first_drop.try_send(info.buffer().unwrap().pts().unwrap().nseconds());
            gst::PadProbeReturn::Drop
        })
        .unwrap();
    let cutoff = dropped
        .recv_timeout(Duration::from_secs(2))
        .expect("first dropped buffer");
    let crossing = measured_from(&levels, cutoff.saturating_sub(99_999_999));
    let interval = crossing.structure().unwrap();
    let start: u64 = interval.get("running-time").unwrap();
    let duration: u64 = interval.get("duration").unwrap();
    assert!(
        start <= cutoff && cutoff < start + duration,
        "the held level touches the gap at {cutoff}: {start} + {duration}"
    );
    let starved = measured_from(&levels, cutoff + 100_000_000);
    assert_eq!(live.bound("source").await, "hw:CARD=A");
    assert!(live
        .h
        .engine
        .device_registry_guard()
        .get("hw:CARD=A")
        .is_some());
    assert_eq!(
        card_of(&live, &mut events, &levels, &starved),
        json!(null),
        "an interval after the selected card's last buffer cannot name it"
    );

    let resume_at = live.h.running_ns();
    pad.remove_probe(probe);
    let resumed = measured_from(&levels, resume_at + 200_000_000);
    assert_eq!(
        card_of(&live, &mut events, &levels, &resumed),
        json!("card:A"),
        "a fully covered interval in the resumed run belongs to the same card"
    );
    assert_eq!(
        card_of(&live, &mut events, &levels, &crossing),
        json!(null),
        "the resumed run cannot lend its card to a held interval crossing the gap"
    );
}

#[tokio::test]
async fn audio_mix_stop_fences_a_held_frame_from_the_successor_report() {
    use super::super::super::audio_mix::SessionLaunch;
    use super::super::{card, engine_with, params};

    let engine = engine_with(card);
    let bus = cerastream_ipc::EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    // Never open a workstation input. The program still owns the public topic.
    engine
        .set_meter_targets(
            serde_json::from_value(json!({
                "targets": [{"input_id": "idle", "device": "embedded"}]
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    let startable = |h: &Harness| {
        let mut session = h.session();
        session.launch.kind = Some(SessionLaunch::Mix);
        let session = parking_lot::Mutex::new(Some(session));
        engine.set_test_session_factory(Arc::new(move || Ok(session.lock().take().unwrap())));
        let (tx, rx) = mpsc::channel();
        h.pipeline
            .bus()
            .unwrap()
            .set_sync_handler(move |_, message| {
                let is_meter_level = message.src().is_some_and(|src| {
                    matches!(src.name().as_str(), PROGRAM_LEVEL_ELEMENT | "a_in_level_0")
                }) && message.structure().is_some_and(|s| s.name() == "level");
                if is_meter_level {
                    let _ = tx.send(message.clone());
                    gst::BusSyncReply::Drop
                } else {
                    gst::BusSyncReply::Pass
                }
            });
        rx
    };
    let feed = |rx: &mpsc::Receiver<gst::Message>, card: &str| {
        let deadline = Instant::now() + Duration::from_secs(3);
        let (mut tail, mut input) = (None, None);
        // A level can include a moment the card delivered too late, and then names no card.
        let (frame, tail, input) = loop {
            let message = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("a level of sound the card delivered in time");
            let structure = message.structure().unwrap();
            if structure.get::<u64>("running-time").unwrap() < 200_000_000 {
                continue;
            }
            let reading = AudioLevel::from_structure(structure).unwrap();
            engine.streaming_levels.note_message(&message);
            if message.src().unwrap().name() == PROGRAM_LEVEL_ELEMENT {
                tail = Some(reading);
            } else {
                input = Some(reading);
            }
            if let (Some(tail), Some(input)) = (&tail, &input) {
                let frame = engine.streaming_levels.take();
                if frame.card.is_some() {
                    break (frame, tail.clone(), input.clone());
                }
            }
        };
        let mut expected = Event::audio_level(
            MeterOwner::Streaming,
            Some(format!("card:{card}")),
            &tail.rms_db,
            &tail.peak_db,
        );
        if let Event::AudioLevel { inputs, .. } = &mut expected {
            inputs.push(AudioInputLevel {
                input_id: "source".to_owned(),
                channels: u8::try_from(input.rms_db.len().max(input.peak_db.len())).unwrap(),
                rms_db: input.rms_db,
                peak_db: input.peak_db,
            });
        }
        (frame, expected)
    };
    let audio = |device: &str| {
        json!({"codec": "opus", "inputs": [
            {"input_id": "source", "device": device, "tracks": [1]}
        ]})
    };
    let first = Harness::new(audio("hw:CARD=A"));
    let first_levels = startable(&first);
    let old = engine.start(params(audio("hw:CARD=A"))).await.unwrap();
    let (frame, expected) = feed(&first_levels, "A");
    engine.advance_audio_meter(frame, Instant::now());
    assert_eq!(
        published(&mut events),
        [serde_json::to_value(&expected).unwrap()]
    );
    engine
        .set_meter_targets(
            serde_json::from_value(json!({
                "targets": [{"input_id": "replacement-idle", "device": "embedded"}]
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    engine.advance_audio_meter(engine.streaming_levels.take(), Instant::now());
    assert!(
        published(&mut events).is_empty(),
        "an idle roster edit must not replace the program report"
    );
    assert_eq!(engine.audio_meter_snapshot().await, Some(expected));
    let (held_before_expiry, _) = feed(&first_levels, "A");
    let (held_at_expiry, _) = feed(&first_levels, "A");

    engine.stop(None).await.unwrap();
    let [ended] = published(&mut events).try_into().unwrap();
    assert_eq!(ended["unavailable"], json!(true));
    assert_eq!(engine.audio_meter_snapshot().await, None);

    let successor = Harness::new(audio("hw:CARD=B"));
    let successor_levels = startable(&successor);
    let next = engine.start(params(audio("hw:CARD=B"))).await.unwrap();
    assert!(old.session_audio.session_seq.is_some());
    assert!(next.session_audio.session_seq > old.session_audio.session_seq);
    engine.advance_audio_meter(held_before_expiry, Instant::now());
    assert_eq!(engine.audio_meter_snapshot().await, None);
    assert!(
        published(&mut events).is_empty(),
        "no retired level or duplicate release report"
    );
    let expired = Instant::now() + Duration::from_secs(2);
    engine.advance_audio_meter(held_at_expiry, expired);
    let [stall] = published(&mut events)
        .try_into()
        .expect("the successor expires despite a retired delivery");
    assert_eq!(
        stall["reason"],
        json!("no_device"),
        "retired delivery cannot rearm the successor"
    );
    assert_eq!(
        engine.audio_meter_snapshot().await,
        Some(Event::audio_level_unavailable(
            MeterUnavailableReason::NoDevice
        ))
    );
    let (current, expected) = feed(&successor_levels, "B");
    engine.advance_audio_meter(current, expired);
    let [notification] = published(&mut events).try_into().unwrap();
    let mut expected_notification = serde_json::to_value(&expected).unwrap();
    expected_notification["seq"] = json!(3);
    assert_eq!(notification, expected_notification);
    assert_eq!(engine.audio_meter_snapshot().await, Some(expected));
    engine.stop(None).await.unwrap();
}
