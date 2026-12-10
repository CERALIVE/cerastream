use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_slot_task_that_panics_still_completes_its_slot_as_abandoned() {
    let runner = Arc::new(Runner::default());
    let mut slot = SessionRetirement::new(false, Instant::now(), &runner);
    let stored = Arc::clone(&runner.changed).notified_owned();
    slot.spawn_native("test-release", || panic!("injected slot task panic"));
    tokio::time::timeout(Duration::from_secs(5), stored)
        .await
        .expect("a panicked slot task still signals");
    assert!(!slot.poll());
    assert!(matches!(slot.failure, Some(RetirementFailure::Abandoned)));
}
