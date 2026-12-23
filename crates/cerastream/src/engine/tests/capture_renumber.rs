use super::*;

fn device(serial: &str, id: &str, rate: &str) -> DiscoveredDevice {
    let entry = CapsEntry::new("image/jpeg").dims(852, 480).framerate(rate);
    let mut row = DiscoveredDevice::video(serial, id).with_caps_entries(vec![entry]);
    row.serial = Some(serial.into());
    row
}

async fn run_projection(matrix: &Matrix, kind: TransitionKind, id: &str) {
    let projection = {
        let inner = matrix.engine.inner.lock();
        let pending = inner.intent.pending.as_ref().expect("transition queued");
        assert_eq!(pending.kind, kind);
        assert_eq!(pending.projection.input_id.as_deref(), Some(id));
        pending.projection.clone()
    };
    matrix.internal_factory(Arc::new(Mutex::new(vec![Ok(projection)])));
    assert!(matrix
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    matrix.await_transition().await;
}

#[derive(Clone, Copy)]
enum Order {
    Primary,
    Backup,
    Together,
}

async fn repeated_moves(order: Order, final_nodes: [&str; 3]) {
    let [final_primary, final_backup, final_spare] = final_nodes;
    gst::init().unwrap();
    let opens = Arc::new(Mutex::new(Vec::new()));
    let record = opens.clone();
    let backup = device("backup", "b-cam", "25/1");
    let mut matrix = Matrix::streaming_probed(
        SERIAL.lock(),
        Engine::new(Config::default(), HardwareKind::Generic),
        vec![device("primary", "a-cam", "30/1"), backup.clone()],
        "a-cam",
        move |id| {
            record.lock().unwrap().push(id.to_owned());
            true
        },
    );
    failover_policy(&matrix, FailoverRatePolicy::Adapt);
    matrix.registry(vec![backup.clone()]);
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
    let engine = matrix.engine.clone();
    let since = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .automatic_failover
        .as_ref()
        .unwrap()
        .since;
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    let spare = device("spare", "spare", "30/1");
    *engine.device_registry_guard() = registry(vec![backup, spare.clone()]);
    run_projection(&matrix, TransitionKind::Adapt, "b-cam").await;
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam", "spare"]);

    for (a, b, other, rate) in [
        ("c-cam", "d-cam", "spare", "25/1"),
        (final_primary, final_backup, final_spare, "30/1"),
    ] {
        let spare = device("spare", other, "30/1");
        opens.lock().unwrap().clear();
        matrix.registry(vec![spare.clone()]);
        let primary = device("primary", a, rate);
        let backup = device("backup", b, "25/1");
        let (first, second) = match order {
            Order::Primary | Order::Together => (primary, backup),
            Order::Backup => (backup, primary),
        };
        if !matches!(order, Order::Together) {
            matrix.registry(vec![spare.clone(), first.clone()]);
        }
        matrix.registry(vec![spare, first.clone(), second.clone()]);
        let active = engine.inner.lock().session.as_ref().unwrap().active.clone();
        if matches!(order, Order::Together) {
            let mut actual = opens.lock().unwrap().clone();
            actual.sort();
            let mut expected = [first.id, second.id];
            expected.sort();
            assert_eq!(actual, expected);
            assert!(expected.contains(&active));
        } else {
            assert_eq!(*opens.lock().unwrap(), [first.id.clone(), second.id]);
            assert_eq!(active, first.id);
        }
        matrix.checkpoint(CaptureState::Degraded, &active, &["spare"]);
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(session.switch_target_pad(a).is_some());
        assert!(session.switch_target_pad(b).is_some());
        if matches!(order, Order::Together) && a == "c-cam" {
            let first_return = session.rebind.as_ref().unwrap().committed_at[a];
            drop(inner);
            engine.rate_adapt_tick_at(first_return + Duration::from_secs(3));
            assert_eq!(
                engine.inner.lock().intent.pending.as_ref().unwrap().kind,
                TransitionKind::Restore
            );
        }
    }
    let returned = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .rebind
        .as_ref()
        .unwrap()
        .committed_at[final_primary];
    engine.rate_adapt_tick_at(returned + Duration::from_millis(2999));
    assert!(engine.inner.lock().intent.pending.is_none());
    // A failed Restore must send the backup recovery request to its current node.
    assert_eq!(
        engine
            .inner
            .lock()
            .rate_adapt_projection
            .as_ref()
            .unwrap()
            .input_id
            .as_deref(),
        Some(final_backup)
    );
    engine.rate_adapt_tick_at(returned + Duration::from_secs(3));
    run_projection(&matrix, TransitionKind::Restore, final_primary).await;
    matrix.checkpoint(CaptureState::Normal, final_primary, &[]);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapted_primary_returns_first_under_its_original_number() {
    repeated_moves(Order::Primary, ["a-cam", "b-cam", "spare"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapted_backup_returns_first_under_another_number() {
    repeated_moves(Order::Backup, ["e-cam", "f-cam", "spare"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapted_backup_does_not_inherit_restore_by_reusing_the_primary_number() {
    repeated_moves(Order::Backup, ["e-cam", "a-cam", "spare"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_spare_cannot_inherit_either_vacated_number() {
    for id in ["b-cam", "a-cam"] {
        repeated_moves(Order::Primary, ["e-cam", "f-cam", id]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_moves_restart_a_queued_restore_dwell() {
    repeated_moves(Order::Together, ["e-cam", "f-cam", "b-cam"]).await;
}
