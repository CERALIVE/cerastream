//! E3 r5: the idle host's owed state across a real untargeted Stop that lands while a
//! tick does device work. Oracles 14 and 15 lift the fence by assigning Idle; these run
//! the Stop to its end, settled or quarantined.

use std::sync::PoisonError;
use std::time::Instant;

use super::joiner::{idle_card, remove_card, HOST_RMS};
use super::tick::{arm_gate, gated, tick_at, GATED_TESTS};
use super::*;

const TOLD: &str = "a subscriber is never told a meter state the subscribers present were not sent";
const REPAID: &str = "the first open tick after the Stop settles repays every subscriber";

/// A legacy stream a real untargeted Stop retires. `quarantined` gives its teardown a
/// worker it cannot join, so the release is never verified and the slot is final.
pub(super) fn legacy_session(engine: &Engine, quarantined: bool) {
    let mut session = Session::fake(Arc::new(NullTransport));
    if quarantined {
        session.audio_thread = Some(std::thread::spawn(|| {
            std::panic::resume_unwind(Box::new("injected teardown failure"))
        }));
    }
    let mut inner = engine.inner.lock();
    inner.session = Some(session);
    inner.legacy_stream = Some(LegacyStream::new().expect("a stream identity"));
}

/// A real untargeted Stop on a thread with its own runtime, as oracle 11's runs: its
/// inline meter steps would otherwise park a server worker. Reports whether it succeeded.
pub(super) fn stop(engine: &Arc<Engine>) -> mpsc::Receiver<bool> {
    let (sent, stopped) = mpsc::channel();
    let engine = Arc::clone(engine);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the Stop's runtime");
        let _ = sent.send(runtime.block_on(engine.stop_impl(None)).is_ok());
    });
    stopped
}

/// The card is removed, and the tick that closes it is held in native work while a
/// real untargeted Stop projects Stopping; then the tick finishes, fenced. Returns
/// whether the Stop succeeded, once it finished.
async fn removal_fenced_by_a_real_stop(
    engine: &Arc<Engine>,
    watcher: &mut Peer,
    now: Instant,
) -> bool {
    remove_card(engine, now);
    let (entered, open) = arm_gate();
    let ticking = {
        let engine = Arc::clone(engine);
        std::thread::spawn(move || tick_at(&engine, now))
    };
    entered
        .recv_timeout(WAIT)
        .expect("the tick reaches the removed card's release");
    let stopped = stop(engine);
    let edge = watcher.line("the Stop projects Stopping").await;
    assert_eq!(edge["params"]["state"], "stopping", "{edge}");
    drop(open);
    ticking.join().expect("the fenced tick finishes");
    stopped.recv_timeout(WAIT).expect("the Stop finishes")
}

/// Oracle 20: the Stop settles. A subscriber joining before any open tick is told
/// nothing the present one was not sent; the first open tick sends both `no_device`,
/// and a subscriber joining after it is hydrated with `no_device`.
#[test]
fn a_real_stop_that_fenced_a_tick_settles_and_the_first_open_tick_repays_everyone() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    let now = Instant::now();
    idle_card(&engine, gated, now);
    legacy_session(&engine, false);
    rig.clients(|path| async move {
        let mut present = Peer::connect(&path, "the present subscriber connects").await;
        present
            .subscribe_audio("the present subscriber subscribes")
            .await;
        let level = present
            .line("the present subscriber is hydrated with the card's level")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([HOST_RMS]), "{level}");
        let mut watcher = Peer::connect(&path, "the watcher connects").await;
        watcher
            .subscribe("status", "the watcher subscribes to status")
            .await;
        let stopped = removal_fenced_by_a_real_stop(&engine, &mut watcher, now).await;
        assert!(stopped, "the Stop succeeds");
        let mut early = Peer::connect(&path, "a subscriber joins before any open tick").await;
        early
            .subscribe_audio("the early subscriber subscribes")
            .await;
        let told = early
            .before_reply("the early subscriber's hello is answered")
            .await;
        let sent = present
            .before_reply("the present subscriber's hello is answered")
            .await;
        assert!(
            sent.is_empty(),
            "the fenced tick and the Stop publish nothing: {sent:?}"
        );
        for line in &told {
            assert_eq!(
                line["params"]["rms_db"],
                json!([HOST_RMS]),
                "{TOLD}: {line}"
            );
        }
        tick_at(&engine, now);
        for (peer, who) in [(&mut present, "present"), (&mut early, "early")] {
            let repaid = peer.line(REPAID).await;
            assert_eq!(repaid["params"]["reason"], "no_device", "{who}: {repaid}");
        }
        let mut late = Peer::connect(&path, "a subscriber joins after the repayment").await;
        late.subscribe_audio("the late subscriber subscribes").await;
        let hydrated = late.line("the late subscriber is hydrated").await;
        assert_eq!(hydrated["params"]["reason"], "no_device", "{hydrated}");
    });
}

/// Oracle 21 documents behaviour, it does not endorse it. The Stop's release cannot be
/// verified, so its slot is quarantined for the process and the Stop fence never lifts
/// (stage A). The meter stays dark: a later tick sends nothing, the present subscriber
/// keeps the last level it was sent, and a subscriber joining gets its acknowledgement
/// and no meter state. Above all, no state nobody was sent reaches anyone.
#[test]
fn a_quarantined_stop_keeps_the_meter_dark_and_tells_a_new_subscriber_nothing() {
    let _serial = GATED_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
    gst::init().expect("GStreamer");
    let rig = Rig::new();
    let engine = Arc::clone(&rig.engine);
    let now = Instant::now();
    idle_card(&engine, gated, now);
    legacy_session(&engine, true);
    rig.clients(|path| async move {
        let mut present = Peer::connect(&path, "the present subscriber connects").await;
        present
            .subscribe_audio("the present subscriber subscribes")
            .await;
        let level = present
            .line("the present subscriber is hydrated with the card's level")
            .await;
        assert_eq!(level["params"]["rms_db"], json!([HOST_RMS]), "{level}");
        let mut watcher = Peer::connect(&path, "the watcher connects").await;
        watcher
            .subscribe("status", "the watcher subscribes to status")
            .await;
        removal_fenced_by_a_real_stop(&engine, &mut watcher, now).await;
        tick_at(&engine, now);
        let mut joiner = Peer::connect(&path, "a subscriber joins after the Stop").await;
        joiner
            .subscribe_audio("the joiner's subscribe is acknowledged")
            .await;
        let told = joiner.before_reply("the joiner's hello is answered").await;
        assert!(told.is_empty(), "{TOLD}; the meter stays dark: {told:?}");
        let sent = present
            .before_reply("the present subscriber's hello is answered")
            .await;
        assert!(
            sent.is_empty(),
            "the present subscriber keeps its last level: {sent:?}"
        );
    });
}
