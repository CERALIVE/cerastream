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
    until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    assert_eq!(record.published(), Some(StopOutcome::Released));
    let mut inner = engine.inner.lock();
    engine.transfer_graphless(&mut inner);
    assert!(
        inner.retiring.is_none() && inner.state != StreamState::Stopping,
        "a second graphless exit after the reap reopened retirement over a vacant engine"
    );
}
