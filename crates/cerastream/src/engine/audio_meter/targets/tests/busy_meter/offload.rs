//! Round 9b: a lifecycle meter step never parks an IPC worker. Each witness serves a real
//! engine through a real IPC server on a ONE-worker runtime. A plain thread holds the
//! meter (or the device monitor) while a Start or a Stop reaches its meter step, and an
//! unrelated request on another connection must be answered before the hold ends; the
//! lifecycle call then completes. Every wait is bounded and nothing sleeps.

use std::path::Path;
use std::sync::{Mutex as StdMutex, PoisonError};

use cerastream_ipc::messages::{
    AudioConfig, BalancerAlgorithm, BitrateConfig, SrtConfig, StartParams, StreamState,
};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use super::handback::state;
use super::joiner::{idle_card, HOST_RMS};
use super::program::{playing, PROGRAM_RMS};
use super::real_stop::legacy_session;
use super::tick::{tick_at, GATED_TESTS};
use super::*;
use crate::engine::audio_meter::mode::MeterMode;
use crate::engine::meter_bridge::off_worker;

const HANDOVER: &str =
    "an unrelated request is answered while a Start waits for the meter to hand over the card";
const PLAYING: &str =
    "an unrelated request is answered while a Start waits for the meter to confirm its program";
const STOPPING: &str = "an unrelated request is answered while an active Stop waits for the meter";
const NO_IDENTITY: &str =
    "an unrelated request is answered while a Stop with no stream identity waits for the meter";
const FAILED: &str =
    "an unrelated request is answered while a failed Start waits for the meter to take the card back";
const RESTORE: &str =
    "an unrelated request is answered while a failed Start waits to restore the audio backend";
const RESTORE_ALONE: &str =
    "a backend restore leaves the worker while it waits for the device monitor";
const PUBLISHED: &str =
    "a lifecycle meter step publishes what it drains inside its job, even when its caller is dropped";
const PENDING: &str = "the lifecycle call is answered only once its meter step ran";
const ONCE: &str =
    "a subscriber is sent the level a repaying tick publishes once, never again as the repayment";
const NEXT_RMS: f64 = -24.0;
const NOT_AT_THE_HANDOVER: &str =
    "an aborted Start is never dropped at its meter handover: it goes on to build its graph";
const NOT_BEFORE_THE_COMMIT: &str =
    "an aborted Start never drops its playing graph: the meter confirmation and the commit are one step";
const NOT_BEFORE_THE_RETIREMENT: &str =
    "an aborted Stop never leaves its stream unretired: its meter step and the retirement are one step";
const HANDED_BACK: &str = "a failed launch's handback is hydrated as the subscribers were sent it";

/// A legacy `start` whose launch takes the meter lease (network ingest, embedded audio).
fn start_request() -> Value {
    serde_json::to_value(start_params()).expect("start params serialize")
}

fn start_params() -> StartParams {
    StartParams {
        source_orientation: None,
        orientation_owner: None,
        format_owner: None,
        locked_size: None,
        picture_shape: None,
        pipeline: "rtmp".to_string(),
        srt: SrtConfig {
            host: "relay".to_string(),
            port: 8890,
            streamid: None,
            latency_ms: 1500,
            latency_max_ms: None,
            reduced_packet_size: None,
            fec: None,
            receiver_supports_fec: false,
        },
        bitrate: BitrateConfig {
            min_bitrate: 500,
            max_bitrate: 6000,
            balancer: BalancerAlgorithm::Fixed,
        },
        input_id: None,
        codec: None,
        resolution: None,
        framerate: None,
        audio: Some(AudioConfig::default()),
        video_passthrough: None,
        input_mode: None,
        composition: None,
        failover_rate_policy: None,
    }
}

/// A transport whose connect is refused.
struct RefusedConnect;

impl Transport for RefusedConnect {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Err(TransportError::Connect(1))
    }

    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stop(&self) {}
}

/// The launch's graph build: plain threads take `locks` and keep them until the
/// returned holds are cleared. The fake session's transport connects, or with `refuse`
/// refuses to: that failure reaches the launch across the connect's `.await`, so its
/// failure path runs on the server's worker, never on a thread a `block_in_place`
/// earlier in the same poll already took the worker from.
fn hold_during_the_build(
    engine: &Arc<Engine>,
    locks: &'static [Lock],
    refuse: bool,
) -> (Arc<StdMutex<Vec<Held>>>, Arc<AtomicUsize>) {
    let holds = Arc::new(StdMutex::new(Vec::new()));
    let builds = Arc::new(AtomicUsize::new(0));
    let (weak, slot, count) = (
        Arc::downgrade(engine),
        Arc::clone(&holds),
        Arc::clone(&builds),
    );
    engine.set_test_session_factory(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        let engine = weak.upgrade().expect("the engine builds");
        let taken: Vec<Held> = locks.iter().map(|lock| hold(&engine, *lock)).collect();
        slot.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(taken);
        if refuse {
            Ok(Session::fake(Arc::new(RefusedConnect)))
        } else {
            Ok(Session::fake(Arc::new(NullTransport)))
        }
    }));
    (holds, builds)
}

/// A meter step reached the meter: an `on_meter` job was submitted, or a synchronous
/// step is about to wait for it.
async fn reached(entering: &mut UnboundedReceiver<()>, what: &str) {
    timeout(WAIT, entering.recv())
        .await
        .unwrap_or_else(|elapsed| panic!("{what}: {elapsed:?}"))
        .expect(what);
}

/// A fresh connection's `hello`, then `list-devices` (the registry and `inner`, never
/// the meter or the monitor), each answered within the bound.
async fn answered(path: &Path, what: &str) {
    let mut peer = Peer::open(path).await;
    let hello = peer.hello().await;
    peer.reply(hello, what).await;
    let id = peer.send("list-devices", json!({})).await;
    let reply = peer.reply(id, what).await;
    assert!(reply.get("result").is_some(), "{what}: {reply}");
}

async fn nothing_yet(peer: &mut Peer) {
    let early = timeout(Duration::ZERO, peer.next()).await;
    assert!(early.is_err(), "{PENDING}: {early:?}");
}

fn release(holds: &StdMutex<Vec<Held>>) -> Held {
    holds
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(0)
}

/// Witness (9b): a Start waits for the meter twice, to hand over the card (the meter held
/// from its handover barrier) and to confirm its program (the meter held through its
/// build). Each time an unrelated request is answered while the Start is pending, and
/// the Start then streams. The handover barrier is the one-time yield before the step.
#[test]
fn a_start_waiting_for_the_meter_never_parks_the_server_worker() {
    gst::init().expect("GStreamer");
    let rig = Rig::with_workers(1);
    let engine = Arc::clone(&rig.engine);
    let (build, _) = hold_during_the_build(&engine, &[Lock::Meter], false);
    let (entered, at_handover) = oneshot::channel();
    let (resume_handover, resume) = oneshot::channel();
    *engine.start_meter_barrier.lock() = Some((entered, resume));
    let (mut entering, _applied) = seam::arm(&engine.audio_meter);
    rig.clients(|path| async move {
        let mut starter = Peer::connect(&path, "the starter connects").await;
        let start = starter.send("start", start_request()).await;
        timeout(WAIT, at_handover)
            .await
            .expect("the Start reaches its handover")
            .expect("the handover barrier");
        let held = hold(&engine, Lock::Meter);
        resume_handover
            .send(())
            .expect("the Start waits at its handover");
        reached(&mut entering, "the Start's handover reaches the meter").await;
        answered(&path, HANDOVER).await;
        nothing_yet(&mut starter).await;
        drop(held);
        reached(&mut entering, "the Start's confirmation reaches the meter").await;
        answered(&path, PLAYING).await;
        nothing_yet(&mut starter).await;
        drop(release(&build));
        let reply = starter
            .reply(start, "the Start completes once the meter is free")
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
        assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    });
}

/// A real untargeted Stop of a live stream, sent while a plain thread holds the meter.
/// The armed yield is the one-time yield at the Stop's entry.
fn stop_waits_for_the_meter(identity: bool, what: &'static str) {
    gst::init().expect("GStreamer");
    let rig = Rig::with_workers(1);
    let engine = Arc::clone(&rig.engine);
    if identity {
        legacy_session(&engine, false);
    } else {
        engine.inner.lock().session = Some(Session::fake(Arc::new(NullTransport)));
    }
    seam::arm_yield(&engine.audio_meter);
    let (mut entering, _applied) = seam::arm(&engine.audio_meter);
    rig.clients(|path| async move {
        let mut stopper = Peer::connect(&path, "the stopper connects").await;
        let held = hold(&engine, Lock::Meter);
        let stop = stopper.send("stop", json!({})).await;
        reached(&mut entering, "the Stop reaches the meter").await;
        answered(&path, what).await;
        nothing_yet(&mut stopper).await;
        drop(held);
        let reply = stopper
            .reply(stop, "the Stop completes once the meter is free")
            .await;
        assert_eq!(reply["result"]["state"], "idle", "{reply}");
    });
}

/// Witness (9b): the shipped untargeted Stop of a legacy stream (`stream_exit.rs`'s
/// current-stream retirement).
#[test]
fn an_active_stop_waiting_for_the_meter_never_parks_the_server_worker() {
    stop_waits_for_the_meter(true, STOPPING);
}

/// The Stop branch for a live session with no identity, which no shipped Stop reaches
/// (class T): converted because it was cheap.
#[test]
fn a_stop_with_no_identity_waiting_for_the_meter_never_parks_the_server_worker() {
    stop_waits_for_the_meter(false, NO_IDENTITY);
}

/// Witness (9b): a Start whose transport refuses to connect takes the card back through
/// the meter, then restores the audio backend through the device monitor. Plain threads
/// hold both from the build; each wait leaves an unrelated request answered, and the
/// Start then fails with its connect error. The restore follows the handback's
/// `block_in_place` in the same poll, which already took the worker from this thread, so
/// the restore's own guard is witnessed by
/// `a_backend_restore_never_parks_the_worker_it_runs_on`.
#[test]
fn a_failed_start_waiting_for_the_meter_or_the_monitor_never_parks_the_server_worker() {
    gst::init().expect("GStreamer");
    let rig = Rig::with_workers(1);
    let engine = Arc::clone(&rig.engine);
    let (build, _) = hold_during_the_build(&engine, &[Lock::Meter, Lock::Monitor], true);
    let (mut entering, _applied) = seam::arm(&engine.audio_meter);
    rig.clients(|path| async move {
        let mut starter = Peer::connect(&path, "the starter connects").await;
        let start = starter.send("start", start_request()).await;
        reached(&mut entering, "the Start's handover reaches the meter").await;
        reached(
            &mut entering,
            "the failed Start's release reaches the meter",
        )
        .await;
        answered(&path, FAILED).await;
        nothing_yet(&mut starter).await;
        drop(release(&build));
        reached(
            &mut entering,
            "the failed Start's restore reaches the monitor",
        )
        .await;
        answered(&path, RESTORE).await;
        nothing_yet(&mut starter).await;
        drop(release(&build));
        let reply = starter
            .reply(start, "the failed Start replies once its restore ran")
            .await;
        assert!(
            reply["error"].to_string().contains("transport connect"),
            "{reply}"
        );
        assert_eq!(engine.inner.lock().state, StreamState::Idle);
    });
}

/// Keep the meter until all three IPC replies arrive. The client runtime's
/// timeout drops the hold even if the server regresses to a blocking lock.
fn failed_start_past_meter_deadline(during_build: bool) {
    use crate::engine::change_policy::ChangeDeadlines;

    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    engine.cfg.lock().audio.backend = AudioBackend::Pipewire;
    engine
        .audio_meter
        .lock()
        .reconfigure_backend(AudioBackend::Pipewire);
    let (send, built) = mpsc::channel();
    let weak = Arc::downgrade(&engine);
    engine.set_test_session_factory(Arc::new(move || {
        assert!(during_build, "a refused backend must not build a graph");
        let held = hold(&weak.upgrade().unwrap(), Lock::Meter);
        send.send(held).expect("the client owns the hold");
        Ok(Session::fake(Arc::new(RefusedConnect)))
    }));
    rig.clients(|path| async move {
        let mut peer = Peer::connect(&path, "the operator connects").await;
        let held = (!during_build).then(|| hold(&engine, Lock::Meter));
        let start = peer.send("start", start_request()).await;
        let failed = peer
            .reply(start, "Start fails while the meter is held")
            .await;
        let reason = if during_build {
            "transport connect"
        } else {
            "audio meter reconfigure: meter busy"
        };
        assert!(failed["error"].to_string().contains(reason), "{failed}");
        let id = {
            let inner = engine.inner.lock();
            assert_eq!(inner.state, StreamState::Stopping);
            assert!(!inner.vacant());
            let slot = inner.retiring.as_ref().expect("retained handback");
            slot.retained_id().unwrap().clone()
        };
        assert!(engine.preview_leg.session_active());
        let stop = peer.send("stop", Value::Null).await;
        let pending = peer.reply(stop, "Stop reports retained custody").await;
        assert_eq!(
            pending["error"]["data"],
            json!({"code":"cerastream.state.stop_retiring","attempt_id":id})
        );
        let retry = peer.send("start", start_request()).await;
        let fenced = peer.reply(retry, "Start is fenced, not queued").await;
        assert_eq!(
            fenced["error"]["data"]["code"],
            "cerastream.state.already_streaming"
        );

        engine.cfg.lock().audio.backend = AudioBackend::Alsa;
        drop(held);
        if during_build {
            drop(built.try_recv().expect("held since graph construction"));
        }
        timeout(WAIT, async {
            loop {
                let changed = engine.runner.changed.notified();
                if engine.inner.lock().vacant() {
                    break;
                }
                changed.await;
            }
        })
        .await
        .expect("the retained handback restores audio and publishes vacancy");
        assert!(!engine.preview_leg.session_active());
        assert_eq!(
            engine.audio_meter.lock().configured_backend(),
            AudioBackend::Alsa
        );
        engine.set_change_deadlines(ChangeDeadlines::PRODUCTION);
        engine.set_test_session_factory(Arc::new(|| Ok(Session::fake(Arc::new(NullTransport)))));
        let next = peer.send("start", start_request()).await;
        let live = peer.reply(next, "the next Start is admitted").await;
        assert_eq!(live["result"]["state"], "streaming", "{live}");
        let stop = peer.send("stop", Value::Null).await;
        let idle = peer.reply(stop, "the replacement stops").await;
        assert_eq!(idle["result"]["state"], "idle", "{idle}");
    });
}

#[test]
fn a_meter_busy_during_backend_preparation_does_not_strand_start_or_stop() {
    failed_start_past_meter_deadline(false);
}

#[test]
fn a_failed_connect_outlasting_meter_handback_keeps_custody_until_release() {
    failed_start_past_meter_deadline(true);
}

/// Witness (9b): the backend restore leaves the worker even as the first wait of its
/// poll, where no earlier `block_in_place` took the worker from it: a task spawned beside
/// it runs while a plain thread holds the device monitor.
#[test]
fn a_backend_restore_never_parks_the_worker_it_runs_on() {
    gst::init().expect("GStreamer");
    let rig = Rig::with_workers(1);
    let engine = Arc::clone(&rig.engine);
    let held = hold(&engine, Lock::Monitor);
    let (mut entering, _applied) = seam::arm(&engine.audio_meter);
    let backend = engine.cfg.lock().audio.backend;
    let server = rig.handle();
    let restore = server.spawn({
        let engine = Arc::clone(&engine);
        async move { engine.apply_audio_backend(backend) }
    });
    rig.clients(|_| async move {
        reached(&mut entering, "the restore reaches the monitor").await;
        timeout(WAIT, server.spawn(async {}))
            .await
            .expect(RESTORE_ALONE)
            .expect("the task beside the restore");
        drop(held);
        let _applied = timeout(WAIT, restore)
            .await
            .expect("the restore finishes once the monitor is free")
            .expect("the restore task");
    });
}

/// Cancellation (9b): an internal dropper (a timeout, shutdown, an abandoned task) may
/// drop a lifecycle future at its meter await. The job keeps its place in the meter
/// queue and publishes what it drains inside the job, so the present subscriber is
/// still told the program ended, and a joiner is hydrated with that end.
#[test]
fn a_dropped_stop_step_still_publishes_the_end_it_drains() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    playing(&engine);
    let (mut entering, mut applied) = seam::arm(&engine.audio_meter);
    let server = rig.handle();
    rig.clients(|path| async move {
        let mut present = Peer::connect(&path, "the present subscriber connects").await;
        present
            .subscribe_audio("the present subscriber subscribes")
            .await;
        let level = present
            .line("the present subscriber is hydrated with the program's level")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([PROGRAM_RMS]), "{level}");
        let held = hold(&engine, Lock::Meter);
        let step = server.spawn({
            let engine = Arc::clone(&engine);
            async move { engine.meter_stream_stopping().await }
        });
        reached(&mut entering, "the Stop's meter step is queued").await;
        step.abort();
        let dropped = timeout(WAIT, step)
            .await
            .expect("the aborted caller must finish while the meter is held")
            .expect_err("the step's caller is dropped");
        assert!(dropped.is_cancelled(), "{dropped}");
        drop(held);
        timeout(WAIT, applied.recv())
            .await
            .expect("the dropped step's job runs")
            .expect("applied");
        let end = present.line(PUBLISHED).await;
        assert_eq!(end["params"]["reason"], "no_device", "{PUBLISHED}: {end}");
        let mut joiner = Peer::connect(&path, "the joiner connects").await;
        joiner.subscribe_audio("the joiner subscribes").await;
        let told = joiner.before_reply("the joiner's hello is answered").await;
        let told: Vec<_> = told.iter().map(state).collect();
        assert_eq!(told, [state(&end)], "{PUBLISHED}");
    });
}

/// The final core review (9b): a joiner that found the meter busy is owed the state,
/// and the next tick publishes a new level. That level repays the debt: every
/// subscriber, the joiner included, is sent it once.
#[test]
fn a_repayment_never_repeats_the_level_its_own_tick_publishes() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    let now = Instant::now();
    let card = idle_card(&engine, released, now);
    rig.clients(|path| async move {
        let mut present = Peer::connect(&path, "the present subscriber connects").await;
        present
            .subscribe_audio("the present subscriber subscribes")
            .await;
        let level = present
            .line("the present subscriber is hydrated with the card's level")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([HOST_RMS]), "{level}");
        let held = hold(&engine, Lock::Meter);
        let mut joiner = Peer::connect(&path, "the joiner connects").await;
        joiner
            .subscribe_audio("the joiner subscribes while the meter is busy")
            .await;
        // The hydration is done after the subscribe reply, before the next RPC.
        let hydrated = joiner
            .before_reply("the joiner's hydration completes while the meter is busy")
            .await;
        assert!(
            hydrated.is_empty(),
            "hydrated with a stale level: {hydrated:?}"
        );
        drop(held);
        post_level(&card, NEXT_RMS);
        tick_at(&engine, now + Duration::from_secs(1));
        for (peer, who) in [(&mut present, "present"), (&mut joiner, "joiner")] {
            let told = peer
                .before_reply("the subscriber's hello is answered")
                .await;
            let levels: Vec<_> = told
                .iter()
                .map(|line| line["params"]["rms_db"].clone())
                .collect();
            assert_eq!(levels, [json!([NEXT_RMS])], "{ONCE}: {who}: {told:?}");
        }
    });
}

/// The order model (spike1 addendum, items 1, 2 and 10): a launch is never dropped at a
/// meter step. A spawned Start is aborted, the way an internal dropper would, while a
/// plain thread holds the meter at its handover (from its barrier) or, `at_confirm`, at
/// its confirmation (through its build). The abort can only take effect at the launch's
/// next `.await`. Returns how many graphs the launch built.
fn abort_while_a_start_waits(rig: &Rig, at_confirm: bool) -> usize {
    let engine = Arc::clone(&rig.engine);
    let locks: &'static [Lock] = if at_confirm { &[Lock::Meter] } else { &[] };
    let (build, builds) = hold_during_the_build(&engine, locks, false);
    let (entered, at_handover) = oneshot::channel();
    let (resume_handover, resume) = oneshot::channel();
    *engine.start_meter_barrier.lock() = Some((entered, resume));
    let (mut entering, _applied) = seam::arm(&engine.audio_meter);
    let server = rig.handle();
    rig.clients(|_path| async move {
        let start = server.spawn({
            let engine = Arc::clone(&engine);
            async move { engine.start_impl(start_params()).await }
        });
        timeout(WAIT, at_handover)
            .await
            .expect("the Start reaches its handover")
            .expect("the handover barrier");
        let held = (!at_confirm).then(|| hold(&engine, Lock::Meter));
        resume_handover
            .send(())
            .expect("the Start waits at its handover");
        reached(&mut entering, "the Start's handover reaches the meter").await;
        if at_confirm {
            reached(&mut entering, "the Start's confirmation reaches the meter").await;
        }
        start.abort();
        drop(held);
        build.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let _ = timeout(WAIT, start)
            .await
            .expect("the aborted Start settles");
    });
    builds.load(Ordering::SeqCst)
}

/// Item 1: an abort issued while the handover waits does not land at the handover.
#[test]
fn an_aborted_start_is_never_dropped_at_its_meter_handover() {
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    assert_eq!(
        abort_while_a_start_waits(&rig, false),
        1,
        "{NOT_AT_THE_HANDOVER}"
    );
}

/// Item 2 (strand class): an abort issued while the confirmation waits cannot drop the
/// playing graph, still a local of the launch: the launch commits it.
#[test]
fn an_aborted_start_never_drops_its_playing_graph() {
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    abort_while_a_start_waits(&rig, true);
    let inner = rig.engine.inner.lock();
    assert!(
        inner.session.is_some() && inner.state == StreamState::Streaming,
        "{NOT_BEFORE_THE_COMMIT}: {:?}",
        inner.state
    );
}

/// Item 3: an untargeted Stop of a legacy stream, aborted while its meter step waits
/// (`stream_exit.rs`'s current-stream retirement), still hands the stream to the
/// retirement that proves its release.
#[test]
fn an_aborted_stop_never_leaves_its_stream_unretired() {
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    legacy_session(&engine, false);
    let (mut entering, _applied) = seam::arm(&engine.audio_meter);
    let server = rig.handle();
    rig.clients(|_path| async move {
        let held = hold(&engine, Lock::Meter);
        let stop = server.spawn({
            let engine = Arc::clone(&engine);
            async move { engine.stop_impl(None).await }
        });
        reached(&mut entering, "the Stop's meter step reaches the meter").await;
        stop.abort();
        drop(held);
        let _ = timeout(WAIT, stop).await.expect("the aborted Stop settles");
        assert!(
            engine.inner.lock().session.is_none(),
            "{NOT_BEFORE_THE_RETIREMENT}"
        );
    });
}

/// Regression (9b): a failed launch hands the card back to the idle meter, and a
/// subscriber joining then is told what the present one was last sent. The failed
/// confirmation's own marker coalesces with the handover's, so this does not tell a
/// confirmation that bypasses `publish_levels` apart (K26 covers the shared function).
#[test]
fn a_failed_launch_hands_the_card_back_as_it_was_sent() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    engine.audio_meter.lock().backend = AudioBackend::Alsa;
    let card = idle_card(&engine, released, Instant::now());
    rig.clients(|path| async move {
        let mut present = Peer::connect(&path, "the present subscriber connects").await;
        present
            .subscribe_audio("the present subscriber subscribes")
            .await;
        let level = present
            .line("the present subscriber is hydrated with the card's level")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([HOST_RMS]), "{level}");
        engine
            .audio_meter_begin_stream(&MeterMode::ProgramAudio, AudioBackend::Alsa)
            .expect("the card is handed over");
        let handoff = present.line("the ALSA handoff is published").await;
        assert_eq!(handoff["params"]["reason"], "handoff", "{handoff}");

        engine.audio_meter_confirm_stream(false);
        assert_ne!(
            card.current_state(),
            gst::State::Null,
            "the failed launch reopens the idle sidecar"
        );
        post_level(&card, NEXT_RMS);
        tick_at(&engine, Instant::now() + Duration::from_secs(1));
        let sent = present
            .before_reply("the failed launch returns the idle meter")
            .await;
        let last = sent.last().expect("a fresh idle reading after failure");
        assert_eq!(last["params"]["rms_db"], json!([NEXT_RMS]), "{last}");
        let mut joiner = Peer::connect(&path, "the joiner connects").await;
        joiner.subscribe_audio("the joiner subscribes").await;
        let told = joiner.before_reply("the joiner's hello is answered").await;
        let told: Vec<_> = told.iter().map(state).collect();
        assert_eq!(told, [state(last)], "{HANDED_BACK}");
    });
}

/// The guard every synchronous lifecycle meter step runs under: on a blocking-pool
/// thread (the runner's pass, `runner.rs`'s `spawn_blocking`), on a current-thread
/// runtime and outside any runtime it runs inline on the calling thread.
#[test]
fn a_synchronous_meter_step_runs_inline_where_no_worker_can_park() {
    let multi = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .expect("a multi-thread runtime");
    let inline = multi
        .block_on(async {
            tokio::task::spawn_blocking(|| {
                let thread = std::thread::current().id();
                off_worker(|| std::thread::current().id()) == thread
            })
            .await
        })
        .expect("the pass thread joins");
    assert!(inline, "a blocking-pool thread runs the step inline");
    let current = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime");
    current.block_on(async { off_worker(|| ()) });
    off_worker(|| ());
}
