//! The graphless exit moves the current identity once (Opus S3 review item A,
//! r18 R3): run again after that identity's slot was reaped, it changes nothing.

use cerastream_ipc::events::StopOutcome;

use super::*;
use crate::engine::start_attempt::LegacyStream;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_a_second_graphless_exit_after_the_reap_changes_nothing() {
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let server = Server::new(engine.clone());
    let mut observer = Peer::connect(&server).await;
    let topics = json!({"topics":["status"],"snapshot":true,"authority":true});
    let subscribed = observer.call("subscribe-events", topics.clone()).await;
    assert_eq!(
        subscribed["result"]["subscribed"], topics["topics"],
        "{subscribed}"
    );
    // The snapshot of the fresh engine is already vacant; only later frames count.
    let snapshot = observer.next().await;
    assert_eq!(snapshot["params"]["snapshot"], true, "{snapshot}");
    let mut owner = LegacyStream::new().unwrap();
    owner.mark_committed();
    let record = Arc::clone(&owner.record);
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
        inner.legacy_stream = Some(owner);
        let _ = inner.stop_ledger.accept(&record, StopCause::Operator);
        engine.transfer_graphless(&mut inner);
        assert!(inner.current_record().is_none() && inner.retiring.is_some());
    }
    let id = json!(record.id);
    until_reaping(&engine, &mut observer, |frame| {
        frame["vacant"] == true && frame["last_end"]["stream_id"] == id
    })
    .await;
    // `publish_end` commits the frame and only then marks the record, both under
    // `inner`; its fanout wakes the subscriber that delivers the frame here. The
    // publishing section finishes under the same lock, so this read takes it
    // instead of sampling the wakeup.
    let mut inner = engine.inner.lock();
    assert_eq!(record.published(), Some(StopOutcome::Released));
    engine.transfer_graphless(&mut inner);
    assert!(
        inner.retiring.is_none() && inner.state != StreamState::Stopping,
        "a second graphless exit after the reap reopened retirement over a vacant engine"
    );
}

/// The end's authority frame is committed before the publishing section marks the
/// record, so a reader that samples the record as soon as the frame arrives can
/// find it unpublished. The existing post-commit unwind holds that window open
/// deterministically, with no sleep: the frame is out and the record is not, and
/// resuming the end under `inner` marks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stageb_the_end_frame_precedes_the_record_publication() {
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let server = Server::new(engine.clone());
    let mut observer = Peer::connect(&server).await;
    let topics = json!({"topics":["status"],"snapshot":true,"authority":true});
    let subscribed = observer.call("subscribe-events", topics.clone()).await;
    assert_eq!(
        subscribed["result"]["subscribed"], topics["topics"],
        "{subscribed}"
    );
    let snapshot = observer.next().await;
    assert_eq!(snapshot["params"]["snapshot"], true, "{snapshot}");
    let mut owner = LegacyStream::new().unwrap();
    owner.mark_committed();
    let record = Arc::clone(&owner.record);
    // The runner pass reaps only under lifecycle; holding it lets this test drive
    // the publication to the seam itself.
    let lifecycle = engine.lifecycle.lock().await;
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
        inner.legacy_stream = Some(owner);
        let _ = inner.stop_ledger.accept(&record, StopCause::Operator);
        engine.transfer_graphless(&mut inner);
        assert!(inner.current_record().is_none() && inner.retiring.is_some());
    }
    let (committed, _at_commit) = mpsc::channel();
    *engine.runner.seams.fail_after_commit.lock() = Some(committed);
    let unwound = timeout(Duration::from_secs(10), async {
        loop {
            let stored = Arc::clone(&engine.runner.changed).notified_owned();
            let raced = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.reap_session_retirement(&mut engine.inner.lock());
            }));
            if raced.is_err() {
                return;
            }
            stored.await;
        }
    })
    .await;
    assert!(
        unwound.is_ok(),
        "the end's publication never reached its post-commit seam"
    );
    assert_eq!(
        record.published(),
        None,
        "the record was marked before its frame"
    );
    let id = json!(record.id);
    let ended = until(&mut observer, |frame| {
        frame["vacant"] == true && frame["last_end"]["stream_id"] == id
    })
    .await;
    assert_end(&ended, &id, "released", "operator");
    {
        let mut inner = engine.inner.lock();
        engine.reap_session_retirement(&mut inner);
        assert_eq!(record.published(), Some(StopOutcome::Released));
        assert!(inner.retiring.is_none(), "the resumed end kept its slot");
    }
    drop(lifecycle);
}
