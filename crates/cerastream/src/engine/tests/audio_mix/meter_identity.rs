//! A program level names a card only when that card alone carried the audio it measured.
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use cerastream_ipc::events::Event;
use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::{json, Value};

use super::super::super::PROGRAM_LEVEL_ELEMENT;
use super::super::{card as card_row, harness::*};
use super::live_harness::Live;
use super::rebind::source_and_mic;
use super::rebind_guards::{poll_once, reached, refused_with, stall_encoder, subscribe, Events};

/// Program level messages, kept from the bus so a test decides when each is noted.
fn program_levels(live: &Live) -> mpsc::Receiver<gst::Message> {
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
    levels
}

/// The first program level measured from `from` on.
fn measured_from(levels: &mpsc::Receiver<gst::Message>, from: u64) -> gst::Message {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = levels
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
    levels: &mpsc::Receiver<gst::Message>,
    from: u64,
) -> (Value, gst::Message) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = measured_from(levels, from);
        let card = card_of(live, events, &message);
        if card != json!(null) {
            return (card, message);
        }
        assert!(Instant::now() < deadline, "no card was ever named");
    }
}

/// The card the meter names when `message` is the level it reads.
fn card_of(live: &Live, events: &mut Events, message: &gst::Message) -> Value {
    live.h.engine.streaming_levels.note_message(message);
    live.h.engine.audio_meter_tick();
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
    assert!(goertzel(&live.h.window(1, 200, 1200), 440.0) > -30.0);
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
    assert!(goertzel(&live.h.window(1, 200, 1200), 440.0) > -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let (card, first) = named_from(&live, &mut events, &levels, 0);
    assert_eq!(card, json!("card:A"));
    live.rebind("hw:CARD=A", "hw:CARD=B").await.unwrap();
    let replied = live.h.running_ns();
    assert_eq!(
        card_of(&live, &mut events, &first),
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
    assert!(goertzel(&live.h.window(1, 200, 1200), 440.0) > -30.0);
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
        goertzel(&live.h.window(1, from, from + 200), 660.0) > -30.0,
        "that level measured the refused camera"
    );
    assert_eq!(card_of(&live, &mut events, &refused), json!(null));
    live.rebind("source", "hw:CARD=C").await.unwrap();
    let replied = live.h.running_ns();
    let (card, _) = named_from(&live, &mut events, &levels, replied);
    assert_eq!(card, json!("card:C"));
}

#[tokio::test]
async fn audio_mix_level_of_another_graph_is_not_published() {
    let live = Live::new(device_first());
    assert!(goertzel(&live.h.window(1, 200, 1200), 440.0) > -30.0);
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
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [2]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 440.0) < -30.0);
    let levels = program_levels(&live);
    let mut events = subscribe(&live);
    let level = measured_from(&levels, 0);
    assert_eq!(card_of(&live, &mut events, &level), json!(null));
}

/// A tick that has read its level is overtaken by what Stop, or Stop and the next Start,
/// does to the session under the engine lock. (Stop itself waits for the tick's meter.)
#[test]
fn audio_mix_level_read_before_its_mix_was_retired_is_not_published() {
    for overtaken_by in ["stopping", "stopped", "another session"] {
        let live = Live::new(device_first());
        assert!(goertzel(&live.h.window(1, 200, 500), 440.0) > -30.0);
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
fn never_named(live: &Live, events: &mut Events, levels: &mpsc::Receiver<gst::Message>) {
    let from = live.h.running_ns();
    let mut read = 0;
    while live.h.running_ns() < from + 1_000_000_000 {
        let message = measured_from(levels, from);
        assert_eq!(card_of(live, events, &message), json!(null));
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
    absent(&carried, 440.0, "the muted camera");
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
    assert!(tone_db(&carried, 440.0) > -30.0 && tone_db(&carried, 1000.0) > -30.0);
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
    assert!(goertzel(&live.h.window(1, 200, 1200), 440.0) > -30.0);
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
            card_of(&live, &mut events, &measured_from(&levels, stopped)),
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
            card_of(&live, &mut events, &measured_from(&levels, stopped)),
            json!(null)
        );
        assert!(Instant::now() < deadline, "never recovered");
    }
    let recovered = live.h.running_ns();
    let (card, _) = named_from(&live, &mut events, &levels, recovered);
    assert_eq!(card, json!("card:A"));
}
