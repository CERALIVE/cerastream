use super::*;
use crate::sources::NullSink;

const GUARD: Duration = Duration::from_secs(5);

fn registry() -> Arc<Mutex<DeviceRegistry>> {
    Arc::new(Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    )))
}

#[test]
fn stalled_initialization_cannot_seed_after_the_caller_times_out() {
    let registry = registry();
    let (entered, building) = mpsc::channel();
    let (resume, held) = mpsc::channel();
    let (released, finished) = mpsc::channel();
    let mut monitor = DeviceMonitor::spawn_with(
        Arc::clone(&registry),
        MonitorConfig::default(),
        move |_| {
            entered.send(()).unwrap();
            held.recv_timeout(GUARD).unwrap();
            Ok(())
        },
        |_, registry, _, _, _, _| {
            lock_recover(registry)
                .observe_added(DiscoveredDevice::audio("stale", "hw:1,0"), Instant::now());
        },
        move |()| released.send(()).unwrap(),
    )
    .unwrap();
    building.recv_timeout(GUARD).unwrap();
    let deadline = Instant::now() + Duration::from_millis(10);
    assert_eq!(
        monitor.initialize_until(deadline).unwrap_err(),
        "device-monitor startup timed out"
    );
    // Even before stop, the expired handshake alone must prevent registration.
    resume.send(()).unwrap();
    finished.recv_timeout(GUARD).unwrap();
    monitor.stop_until(Instant::now() + GUARD).unwrap();
    let mut rows = lock_recover(&registry);
    rows.flush(Instant::now());
    assert!(rows.is_empty());
}

#[test]
fn stalled_native_teardown_keeps_its_release_receipt_for_retry() {
    let (entered, closing) = mpsc::channel();
    let (resume, held) = mpsc::channel();
    let mut monitor = DeviceMonitor::spawn_with(
        registry(),
        MonitorConfig::default(),
        |_| Ok(()),
        |_, _, _, _, _, _| {},
        move |()| {
            entered.send(()).unwrap();
            held.recv_timeout(GUARD).unwrap();
        },
    )
    .unwrap();
    monitor.initialize_until(Instant::now() + GUARD).unwrap();
    closing.recv_timeout(GUARD).unwrap();
    assert_eq!(
        monitor.stop_until(Instant::now()),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    resume.send(()).unwrap();
    monitor.stop_until(Instant::now() + GUARD).unwrap();
    monitor.stop_until(Instant::now()).unwrap();
}
