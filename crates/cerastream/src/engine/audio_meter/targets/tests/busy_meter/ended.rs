//! E3 r5: with no idle card and no roster, the marker a Stop publishes when the program
//! ends is the only meter state no snapshot could reproduce. A subscriber joining after
//! it is told that marker, and never one older than what the others were sent since.

use std::path::Path;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use super::handback::{state, unacknowledged};
use super::joiner::{idle_card, silent_alsa_card, silent_card, HOST_RMS};
use super::program::{playing, PROGRAM_RMS};
use super::real_stop::{legacy_session, stop};
use super::tick::{tick_at, GATED_TESTS};
use super::*;
use crate::engine::audio_meter::demotion::SILENT_PROBE_WINDOW;
use crate::engine::audio_meter::mode::MeterMode;

const REPRODUCED: &str =
    "a subscriber joining after the program ended is told the end marker the others were sent";
const OLDER: &str = "a subscriber is never told an end marker older than what the others were sent";
const INVALIDATED: &str = "a roster change invalidates the end marker until the roster reports";
const NEW_LIFECYCLE: &str =
    "a new program never serves the previous Stop's end marker as its state";

/// A program's level is on the wire with no idle card and no roster (oracle 11's
/// program). With `retarget`, the present subscriber's own `set-meter-targets` first
/// clears a roster. Then a real untargeted Stop ends the program. Returns the present
/// subscriber and the end marker it was sent.
async fn program_ended(engine: &Arc<Engine>, path: &Path, retarget: bool) -> (Peer, Value) {
    let mut present = Peer::connect(path, "the present subscriber connects").await;
    present
        .subscribe_audio("the present subscriber subscribes")
        .await;
    let level = present
        .line("the present subscriber is hydrated with the program's level")
        .await;
    assert_eq!(level["params"]["rms_db"], json!([PROGRAM_RMS]), "{level}");
    if retarget {
        engine.audio_meter.lock().set_targets(&[wire_target(B)]);
        let cleared = present
            .send("set-meter-targets", json!({"targets": []}))
            .await;
        present
            .reply(cleared, "clearing the roster is acknowledged")
            .await;
    }
    let stopped = stop(engine).recv_timeout(WAIT).expect("the Stop finishes");
    assert!(stopped, "the Stop succeeds");
    let end = present
        .line("the present subscriber is sent the program's end")
        .await;
    assert_eq!(end["params"]["reason"], "no_device", "{end}");
    (present, end)
}

async fn told_on_joining(path: &Path) -> Vec<Value> {
    let mut joiner = Peer::connect(path, "the joiner connects").await;
    joiner.subscribe_audio("the joiner subscribes").await;
    joiner.before_reply("the joiner's hello is answered").await
}

fn ended_program(retarget: bool) {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (_present, end) = program_ended(&engine, &path, retarget).await;
        let told = told_on_joining(&path).await;
        let told: Vec<_> = told.iter().map(state).collect();
        assert_eq!(told, [state(&end)], "{REPRODUCED}");
    });
}

/// Oracle 22 (class R): a Stop ends the program, then a subscriber joins.
#[test]
fn a_subscriber_joining_after_a_stop_with_no_idle_source_is_told_the_end_marker() {
    ended_program(false);
}

/// Oracle 23 (class T): the present subscriber clears its roster, then a Stop ends the
/// program, then a subscriber joins.
#[test]
fn a_subscriber_joining_after_a_retarget_and_a_stop_is_told_the_end_marker() {
    ended_program(true);
}

/// Oracle 24: after the end marker, an idle card's level reaches the present
/// subscriber; then a launching ALSA program takes that shared host away. A subscriber
/// joining then is never told the older end marker.
#[test]
fn an_end_marker_older_than_an_idle_level_is_never_hydrated() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, _) = program_ended(&engine, &path, false).await;
        idle_card(&engine, released, Instant::now());
        let level = present
            .line("the idle card's level reaches the present subscriber")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([HOST_RMS]), "{level}");
        engine
            .audio_meter_begin_stream(&MeterMode::ProgramAudio, AudioBackend::Alsa)
            .expect("an ALSA program bars the shared idle host");
        for line in told_on_joining(&path).await {
            assert_eq!(state(&line), state(&level), "{OLDER}: {line}");
        }
    });
}

/// Oracle 25: after the end marker, a roster's reading reaches the present subscriber,
/// then the roster is cleared. A subscriber joining then is never told the older end
/// marker.
#[test]
fn an_end_marker_older_than_a_roster_reading_is_never_hydrated() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, _) = program_ended(&engine, &path, false).await;
        engine.audio_meter.lock().set_targets(&[wire_target(B)]);
        open_capture(&engine, B, B_RMS, released);
        tick_at(&engine, Instant::now());
        let b = present
            .line("B's reading reaches the present subscriber")
            .await;
        assert_eq!(reading(&b), (json!("mic"), json!(B_RMS)), "{b}");
        let cleared = present
            .send("set-meter-targets", json!({"targets": []}))
            .await;
        present
            .reply(cleared, "clearing the roster is acknowledged")
            .await;
        for line in told_on_joining(&path).await {
            assert_eq!(state(&line), state(&b), "{OLDER}: {line}");
        }
    });
}

/// Oracle 26 (GPT r5 HIGH, the silent-host variant of 24): after the end marker, a
/// shared idle card appears and opens but delivers nothing, so its ticks publish
/// nothing. Its silent probe then retires it, and the reopen is refused because the
/// release is never acknowledged. Nothing newer was ever sent: a subscriber joining
/// then is told the end marker.
#[test]
fn a_silent_idle_host_that_published_nothing_leaves_the_end_marker_hydratable() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, end) = program_ended(&engine, &path, false).await;
        let opened = Instant::now();
        silent_card(&engine, unacknowledged, opened);
        tick_at(
            &engine,
            opened + SILENT_PROBE_WINDOW + Duration::from_secs(1),
        );
        assert!(
            engine.audio_meter.lock().live.is_none(),
            "the silent probe retired the host and its reopen was refused"
        );
        let sent = present
            .before_reply("the present subscriber's hello is answered")
            .await;
        assert!(
            sent.is_empty(),
            "the silent card published nothing: {sent:?}"
        );
        let told: Vec<_> = told_on_joining(&path).await.iter().map(state).collect();
        assert_eq!(told, [state(&end)], "{REPRODUCED}");
    });
}

/// Oracle 27 (GPT r5 MEDIUM): after the end marker, a second program takes the lease
/// and plays without reporting yet. A subscriber joining then, and the repayment a busy
/// subscribe owes, never present the previous Stop's marker as the new program's state.
#[test]
fn a_new_program_never_serves_the_previous_end_marker_as_its_state() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, _) = program_ended(&engine, &path, false).await;
        engine
            .audio_meter_begin_stream(&MeterMode::ProgramAudio, AudioBackend::Pipewire)
            .expect("the second program takes the lease");
        engine.audio_meter_confirm_stream(true);
        let told = told_on_joining(&path).await;
        assert!(told.is_empty(), "{NEW_LIFECYCLE}: {told:?}");
        let meter = hold(&engine, Lock::Meter);
        let mut busy = Peer::connect(&path, "a subscriber finds the meter busy").await;
        busy.subscribe_audio("the busy subscriber subscribes").await;
        let held = busy
            .before_reply("the busy subscriber's hello is answered")
            .await;
        assert!(
            held.is_empty(),
            "no hydration while the meter is held: {held:?}"
        );
        drop(meter);
        tick_at(&engine, Instant::now());
        for (peer, who) in [(&mut present, "present"), (&mut busy, "busy")] {
            let repaid = peer.before_reply("the repayment tick").await;
            assert!(repaid.is_empty(), "{NEW_LIFECYCLE}: {who}: {repaid:?}");
        }
    });
}

/// Oracle 28: after the end marker, an idle card's level reaches the present
/// subscriber; then a backend change retires that host, publishing nothing. A
/// subscriber joining then is never told the older end marker: the level's
/// publication replaced it.
#[test]
fn a_published_idle_level_replaces_the_end_marker_for_good() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, _) = program_ended(&engine, &path, false).await;
        idle_card(&engine, released, Instant::now());
        let level = present
            .line("the idle card's level reaches the present subscriber")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([HOST_RMS]), "{level}");
        engine
            .audio_meter
            .lock()
            .reconfigure_backend(AudioBackend::Alsa);
        let told = told_on_joining(&path).await;
        assert!(told.is_empty(), "{OLDER}: {told:?}");
    });
}

/// Oracle 29: rule (b) alone. After the end marker, the present subscriber sets a roster
/// and no tick publishes anything yet. A subscriber joining in that window is told
/// nothing: the roster invalidated the marker, and its first tick reports.
#[test]
fn a_roster_change_invalidates_the_end_marker_before_any_publication() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, _) = program_ended(&engine, &path, false).await;
        let set = present.send("set-meter-targets", targets(B)).await;
        present.reply(set, "the roster is acknowledged").await;
        let told = told_on_joining(&path).await;
        assert!(told.is_empty(), "{INVALIDATED}: {told:?}");
    });
}

/// Oracle 30 (GPT r6 HIGH; Opus follow-up A): after the end marker, CeraUI's next Start
/// selects ALSA, whose idle card opens silently. The audio Start is refused with
/// `audio.device_busy`, because the card's release is never acknowledged, and the
/// failed Start's cleanup restores PipeWire, which has no idle source, retiring that
/// host. The repayment tick then has only the retained marker to send, and a
/// subscriber joining after it is told the end marker.
#[test]
fn a_refused_start_keeps_the_end_marker_hydratable() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let (mut present, end) = program_ended(&engine, &path, false).await;
        engine
            .audio_meter
            .lock()
            .reconfigure_backend(AudioBackend::Alsa);
        silent_alsa_card(&engine, unacknowledged, Instant::now());
        let refused = engine.audio_meter_begin_stream(&MeterMode::ProgramAudio, AudioBackend::Alsa);
        assert_eq!(
            refused,
            Err("audio.device_busy"),
            "the second Start is refused"
        );
        engine
            .audio_meter
            .lock()
            .reconfigure_backend(AudioBackend::Pipewire);
        tick_at(&engine, Instant::now());
        let repaid = present.before_reply("the repayment tick").await;
        assert!(
            repaid.iter().all(|line| state(line) == state(&end)),
            "the refused Start published nothing newer: {repaid:?}"
        );
        let told: Vec<_> = told_on_joining(&path).await.iter().map(state).collect();
        assert_eq!(told, [state(&end)], "{REPRODUCED}");
    });
}
