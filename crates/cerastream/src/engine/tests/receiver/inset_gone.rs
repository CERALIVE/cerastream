//! A camera of the running layout is unplugged while the new inset still owes its first
//! picture, and no error reaches the bus. Discovery knows, or only the USB port.
use super::*;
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
        let stage = Stage::start(2, true, false).await;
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
            let edit =
                json!({"composition":{"secondary_input_id":"third","layout":"pip-bottom-left"}});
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

async fn goes_on_with_the_old_inset(mut stage: Stage) {
    stage.list();
    stage.settle().await.unwrap();
    assert_eq!(stage.viewers_see().await.unwrap(), Some(Look::one(SECOND)));
    stage.stop().await.unwrap();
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

/// The main is open through libuvc, which hides its node. Only its USB port tells.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hidden_main_is_there_until_its_usb_port_is_empty() {
    if !isolated() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut waiting = Waiting::start(|stage, rows| {
        let held = DiscoveredDevice {
            id: "front".into(),
            ..bench(root.path())
        };
        let mut inner = stage.engine.inner.lock();
        let mut legs = inner.session.as_mut().unwrap().legs.iter_mut();
        legs.find(|leg| leg.id == "front").unwrap().held_device = Some(Box::new(held));
        rows.retain(|row| row.id != "front");
    })
    .await;
    for _ in 0..6 {
        camera_pictures::arrives(PAIR).await.unwrap();
    }
    assert!(!waiting.worker.is_finished(), "a hidden node is no unplug");
    let lost = Instant::now();
    waiting.unplug(MAIN);
    std::fs::remove_file(root.path().join("sys/bus/usb/devices/5-1")).unwrap();
    let stage = waiting.keeps_the_old_inset(lost).await;
    // Its element reports the silence later.
    order::fail_camera(&stage.engine, "front").await;
    goes_on_with_the_old_inset(stage).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_previous_inset_unplugged_during_the_wait_does_not_stay_frozen() {
    if !isolated() {
        return;
    }
    let mut waiting = Waiting::start(|_, _| {}).await;
    waiting.unplug(SECOND);
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    assert!(
        !waiting.worker.is_finished(),
        "the new camera can still come"
    );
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
