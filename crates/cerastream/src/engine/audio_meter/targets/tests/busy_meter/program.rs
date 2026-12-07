//! E3 r3: a tick that a Stop fenced while it held native work publishes nothing,
//! and leaves no trace of it: the Stop still ends the program on the wire, and a
//! subscriber is never hydrated with a state nobody was sent.

use std::sync::PoisonError;
use std::time::{Duration, Instant};

use cerastream_core::preview::AudioLevel;
use cerastream_ipc::messages::StreamState;

use super::tick::{arm_gate, gated, tick_at, GATED_TESTS};
use super::*;
use crate::engine::audio_meter::mode::MeterMode;

pub(super) const PROGRAM_RMS: f64 = -12.0;
const ENDED: &str = "an active Stop that fenced a stalled tick still ends the program on the wire";
const FENCED: &str = "a hydration never returns a state a fenced tick did not publish";

/// A program plays with one published level and no idle card or target roster. A
/// capture the roster just dropped is still retiring, so the next tick holds native
/// work (its release, through the gate). Returns when the program started.
pub(super) fn playing(engine: &Engine) -> Instant {
    let started = Instant::now();
    engine
        .audio_meter_begin_stream(&MeterMode::ProgramAudio, AudioBackend::Alsa)
        .expect("the program takes the meter");
    engine.audio_meter_confirm_stream(true);
    engine.audio_meter.lock().set_targets(&[wire_target(A)]);
    open_capture(engine, A, A_RMS, gated);
    engine.audio_meter.lock().set_targets(&[]);
    let level = AudioLevel::new(0, vec![PROGRAM_RMS], vec![PROGRAM_RMS + 3.0]);
    let published =
        engine
            .audio_meter
            .lock()
            .publish_program_level((level, Vec::new()), None, started);
    assert_eq!(published.len(), 1, "the program's level is published");
    crate::engine::meter_bridge::publish_levels(
        &mut engine.audio_meter.lock(),
        &engine.bus,
        published,
    );
    started
}

/// Oracle 11: the program's level is on the wire. A tick past the program's delivery
/// deadline is held in native work while an active legacy Stop projects Stopping; the
/// tick's stall marker is fenced. The Stop's own end marker must still reach the
/// subscriber: it may not be taken for a duplicate of the marker nobody was sent.
#[test]
fn an_active_stop_that_fences_a_stalled_tick_still_ends_the_program_on_the_wire() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    let started = playing(&engine);
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(Session::fake(Arc::new(NullTransport)));
        inner.legacy_stream = Some(LegacyStream::new().expect("a stream identity"));
    }
    rig.clients(|path| async move {
        let mut subscriber = Peer::connect(&path, "the subscriber connects").await;
        subscriber
            .subscribe_audio("the subscriber subscribes while the program plays")
            .await;
        let level = subscriber
            .line("the subscriber is hydrated with the program's level")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([PROGRAM_RMS]), "{level}");
        let mut watcher = Peer::connect(&path, "the watcher connects").await;
        watcher
            .subscribe("status", "the watcher subscribes to status")
            .await;
        let (entered, open) = arm_gate();
        let ticking = {
            let engine = Arc::clone(&engine);
            std::thread::spawn(move || tick_at(&engine, started + Duration::from_secs(30)))
        };
        entered
            .recv_timeout(WAIT)
            .expect("the tick reaches the retiring capture's release");
        // The untargeted Stop's body on a thread of its own: its inline meter wait (the
        // release-gated follow-up) would park a server worker and stall these sockets.
        let (stopped, stop) = mpsc::channel();
        {
            let engine = Arc::clone(&engine);
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("the Stop's runtime");
                let _ = stopped.send(runtime.block_on(engine.stop_impl(None)));
            });
        }
        let edge = watcher.line("the active Stop projects Stopping").await;
        assert_eq!(edge["params"]["state"], "stopping", "{edge}");
        drop(open);
        ticking.join().expect("the fenced tick finishes");
        let end = subscriber.line(ENDED).await;
        assert_eq!(end["params"]["unavailable"], true, "{ENDED}: {end}");
        assert_eq!(end["params"]["reason"], "no_device", "{ENDED}: {end}");
        let result = stop.recv_timeout(WAIT).expect("the Stop finishes");
        assert!(result.is_ok(), "the Stop succeeds: {result:?}");
    });
}

/// Oracle 12: the same fenced tick, then a subscriber arrives before any Stop step
/// takes the meter. What it is told, by hydration or by the snapshot owed once the
/// fence lifts, is the level subscribers were sent, never a stall marker of the
/// fenced tick. The program delivers again before that open tick, so it has not
/// stalled by then.
#[test]
fn a_hydration_never_returns_a_state_a_fenced_tick_did_not_publish() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    let started = playing(&engine);
    let (entered, open) = arm_gate();
    let ticking = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || tick_at(&engine, started + Duration::from_secs(30)))
    };
    entered
        .recv_timeout(WAIT)
        .expect("the tick reaches the retiring capture's release");
    engine
        .inner
        .try_lock_for(WAIT)
        .expect("`inner` is free while the tick does device work")
        .state = StreamState::Stopping;
    drop(open);
    ticking.join().expect("the fenced tick finishes");
    rig.clients(|path| async move {
        let mut late = Peer::connect(&path, "the late subscriber connects").await;
        late.subscribe_audio("a subscribe after the fenced tick is answered")
            .await;
        let hydrated = late
            .before_reply("the late subscriber's hello is answered")
            .await;
        let resumed = started + Duration::from_secs(31);
        engine.inner.lock().state = StreamState::Idle;
        engine.audio_meter.lock().note_program_delivery(resumed);
        tick_at(&engine, resumed);
        let owed = late
            .line("a subscriber after the fenced tick hears the program once the fence lifts")
            .await;
        for told in hydrated.iter().chain([&owed]) {
            assert_eq!(
                told["params"]["rms_db"],
                json!([PROGRAM_RMS]),
                "{FENCED}: {told}"
            );
        }
    });
}
