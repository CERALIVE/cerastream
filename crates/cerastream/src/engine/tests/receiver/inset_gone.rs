//! A camera of the running layout is unplugged while the new inset still owes its first
//! picture, and no error reaches the bus. Discovery knows, or only the USB port.
use super::*;
use crate::engine::config_change_tests::kept_link::outage;
use crate::engine::tests::camera_identity::bench;

const PAIR: Look = Look {
    main: Some(MAIN),
    inset: Some(SECOND),
};

struct Waiting {
    stage: Stage,
    rows: Vec<DiscoveredDevice>,
    worker: tokio::task::JoinHandle<cerastream_ipc::messages::ChangeConfigResult>,
    allow: Arc<std::sync::atomic::AtomicBool>,
}

impl Waiting {
    async fn start(prepare: impl FnOnce(&Stage, &mut Vec<DiscoveredDevice>)) -> Self {
        set_up(HD, 30);
        Self::on(Stage::start(2, true, false).await, prepare).await
    }

    async fn on(stage: Stage, prepare: impl FnOnce(&Stage, &mut Vec<DiscoveredDevice>)) -> Self {
        camera_pictures::arrives(PAIR).await.unwrap();
        let engine = Arc::clone(&stage.engine);
        {
            let mut inner = engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            session.composition.as_mut().unwrap().property_writes = Some(Arc::default());
        }
        let mut rows = stage.rows();
        rows.push(device("third", "serial-C", sizes(THIRD)));
        prepare(&stage, &mut rows);
        *engine.device_registry_guard() = registry_with_devices(rows.clone());
        let (blocked, allow) = live_tail::withhold(&engine);
        let worker = tokio::spawn(async move {
            let edit = json!({"attempt_id":"inset","composition":{"secondary_input_id":"third","layout":"pip-bottom-left"}});
            engine
                .change_config(serde_json::from_value(edit).unwrap())
                .await
                .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(5), blocked)
            .await
            .unwrap()
            .unwrap();
        Self {
            stage,
            rows,
            worker,
            allow,
        }
    }

    /// Nothing tells the bus.
    fn unplug(&mut self, at: usize) {
        let camera = &mut self.stage.cameras[at];
        camera.plugged = false;
        let id = camera.id.clone();
        self.stage.expects();
        self.rows.retain(|row| row.id != id);
        GONE.lock().push(id);
        *self.stage.engine.device_registry_guard() = registry_with_devices(self.rows.clone());
    }

    /// The new camera can deliver now, well inside its budget.
    async fn keeps_the_old_inset(self, lost: Instant) -> Stage {
        self.allow.store(true, Ordering::Release);
        let reply = self.worker.await.unwrap();
        let took = lost.elapsed();
        assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
        assert_eq!(
            reply.reason.as_deref(),
            Some("inset camera not needed: the main camera was lost")
        );
        assert!(took < Duration::from_secs(1), "{took:?}");
        {
            let inner = self.stage.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert!(session.leg_pad("rear").is_some() && session.leg_pad("third").is_none());
            let intended = inner.intent.intended.as_ref().unwrap();
            let layout = intended.composition.as_ref().unwrap();
            assert_eq!(layout.secondary_input_id, "rear");
        }
        self.stage
    }
}

/// The camera is open through libuvc, which hides its node. Only its USB port tells.
fn hide<'a>(
    root: &'a std::path::Path,
    id: &'a str,
) -> impl FnOnce(&Stage, &mut Vec<DiscoveredDevice>) + 'a {
    move |stage, rows| {
        let held = DiscoveredDevice {
            id: id.into(),
            ..bench(root)
        };
        let mut inner = stage.engine.inner.lock();
        let mut legs = inner.session.as_mut().unwrap().legs.iter_mut();
        legs.find(|leg| leg.id == id).unwrap().held_device = Some(Box::new(held));
        rows.retain(|row| row.id != id);
    }
}

/// Neither the hidden node nor a failed read of the unit is an unplug.
async fn stays(waiting: &Waiting, port: &std::path::Path, attribute: &str) {
    for unreadable in [false, true] {
        if unreadable {
            let attribute = port.join(attribute);
            std::fs::remove_file(&attribute).unwrap();
            std::fs::create_dir(&attribute).unwrap();
        }
        for _ in 0..6 {
            camera_pictures::arrives(PAIR).await.unwrap();
        }
        assert!(!waiting.worker.is_finished(), "unreadable: {unreadable}");
    }
}

async fn goes_on_with_the_old_inset(mut stage: Stage) {
    takes_over(&mut stage).await;
    stage.stop().await.unwrap();
}

async fn takes_over(stage: &mut Stage) {
    stage.list();
    stage.settle().await.unwrap();
    assert_eq!(stage.viewers_see().await.unwrap(), Some(Look::one(SECOND)));
}

/// The uplink goes too while the new inset is held. Neither the undo nor the old inset taking
/// over spends a retry, starts a new count or dials.
async fn during_an_outage(replaced: bool) {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut line = None;
    let stage = Stage::prepared(2, Set::new(true), false, None, |fixture, engine| {
        let (wire, own) = outage::wire(engine);
        fixture.set_transport(engine, wire);
        line = Some(own);
    })
    .await;
    let engine = Arc::clone(&stage.engine);
    engine.set_bus(cerastream_ipc::EventBus::new());
    let mut events = engine.bus.get().unwrap().subscribe();
    let (uplink, log) = line.unwrap();
    let link = outage::Streaming {
        engine,
        uplink,
        log,
    };
    let mut waiting = Waiting::on(stage, |_, _| {}).await;
    link.cut(outage::waiting(outage::LATER_MS)).await;
    if replaced {
        link.reconnect().await;
        assert_eq!(*link.log.lock(), ["dial 0", "close 0", "dial 0"]);
    }
    assert!(!waiting.worker.is_finished(), "the new inset is still held");

    let lost = Instant::now();
    waiting.unplug(MAIN);
    let mut stage = waiting.keeps_the_old_inset(lost).await;
    let told: Vec<_> = (0..events.len())
        .map(|_| json!(events.try_recv().unwrap().params))
        .collect();
    assert_previous_status(&told);
    takes_over(&mut stage).await;
    if replaced {
        let (down, retries) = link.session(|session| {
            let down = session.egress.down.load(Ordering::SeqCst);
            (down, session.reconnect)
        });
        assert!(!down && !retries.is_active(), "{retries:?}");
        assert_eq!(retries.attempt_count(), 0);
        assert_eq!(*link.log.lock(), ["dial 0", "close 0", "dial 0"]);
        stage.stop().await.unwrap();
    } else {
        link.expect_the_same_retry("old inset alone");
        link.expect_return_on(0).await;
        camera_pictures::none_was_wrong().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_unplugged_after_the_socket_was_replaced_leaves_the_previous_inset() {
    during_an_outage(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_unplugged_during_an_outage_leaves_the_previous_inset_and_the_retries() {
    during_an_outage(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_unplugged_during_the_wait_ends_it_for_the_previous_inset() {
    if !isolated() {
        return;
    }
    let mut waiting = Waiting::start(|_, _| {}).await;
    let lost = Instant::now();
    waiting.unplug(MAIN);
    goes_on_with_the_old_inset(waiting.keeps_the_old_inset(lost).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hidden_main_is_there_until_its_usb_port_is_empty() {
    if !isolated() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let port = root.path().join("sys/bus/usb/devices/5-1");
    let mut waiting = Waiting::start(hide(root.path(), "front")).await;
    stays(&waiting, &port, "idProduct").await;
    let lost = Instant::now();
    waiting.unplug(MAIN);
    std::fs::remove_file(port).unwrap();
    let stage = waiting.keeps_the_old_inset(lost).await;
    // Its element reports the silence later.
    order::fail_camera(&stage.engine, "front").await;
    goes_on_with_the_old_inset(stage).await;
}

/// Discovery can miss the port and the model of a camera that is still on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_incomplete_row_of_the_main_does_not_end_the_wait() {
    if !isolated() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut incomplete = Vec::new();
    let waiting = Waiting::start(|stage, rows| {
        incomplete.clone_from(rows);
        let row = rows.iter_mut().find(|row| row.id == "front").unwrap();
        let unit = bench(root.path());
        row.platform_hints = unit.platform_hints;
        row.physical_group_id = unit.physical_group_id;
        row.usb_attachment = unit.usb_attachment;
        let mut inner = stage.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.cameras.opened("front", row);
    })
    .await;
    *waiting.stage.engine.device_registry_guard() = registry_with_devices(incomplete);
    for _ in 0..6 {
        camera_pictures::arrives(PAIR).await.unwrap();
    }
    assert!(!waiting.worker.is_finished());
    installs(waiting).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_previous_inset_unplugged_during_the_wait_does_not_stay_frozen() {
    if !isolated() {
        return;
    }
    let mut waiting = Waiting::start(|_, _| {}).await;
    waiting.unplug(SECOND);
    goes_on_without_the_old_inset(waiting).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hidden_previous_inset_is_there_until_its_usb_port_is_empty() {
    if !isolated() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let port = root.path().join("sys/bus/usb/devices/5-1");
    let mut waiting = Waiting::start(hide(root.path(), "rear")).await;
    stays(&waiting, &port, "devnum").await;
    waiting.unplug(SECOND);
    std::fs::remove_file(port).unwrap();
    goes_on_without_the_old_inset(waiting).await;
}

async fn goes_on_without_the_old_inset(waiting: Waiting) {
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    assert!(
        !waiting.worker.is_finished(),
        "the new camera can still come"
    );
    installs(waiting).await;
}

async fn installs(waiting: Waiting) {
    let installed = Look {
        inset: Some(THIRD),
        ..PAIR
    };
    camera_pictures::expect(vec![(1, installed)]);
    waiting.allow.store(true, Ordering::Release);
    let applied = waiting.worker.await.unwrap();
    assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
    camera_pictures::arrives(installed).await.unwrap();
    waiting.stage.stop().await.unwrap();
}
