//! Use the real Start, dwell, rejoin, Apply and rollback. Only the camera and
//! transport IO are synthetic. No operator snapshot is injected.
use super::*;
use serde_json::json;

fn device(id: &str, w: u32, h: u32, fps: &str) -> DiscoveredDevice {
    DiscoveredDevice::video(id, id)
        .with_caps_entries(vec![CapsEntry::new("image/jpeg").dims(w, h).framerate(fps)])
}

struct Backup {
    engine: Arc<Engine>,
    refuse: Arc<parking_lot::Mutex<Option<&'static str>>>,
    front: DiscoveredDevice,
    rear: DiscoveredDevice,
}

impl Backup {
    async fn start(fixture: &Fixture, selected: bool, rate_only: bool) -> Self {
        let pair = Self::live(
            fixture,
            selected,
            rate_only,
            true,
            Arc::new(StubTransport),
            device,
        )
        .await;
        let engine = &pair.engine;
        let original = if rate_only { "720x1280" } else { "1080x1920" };
        assert_eq!(on_air(engine).unwrap().1, original);
        let since = pair.lose_front();
        assert_eq!(on_air(engine).unwrap().1, original);
        engine.rate_adapt_tick_at(since + Duration::from_secs(5));
        run_pending(engine).await;
        pair
    }
    async fn live(
        fixture: &Fixture,
        selected: bool,
        rate_only: bool,
        vertical: bool,
        transport: Arc<dyn Transport>,
        device: fn(&str, u32, u32, &str) -> DiscoveredDevice,
    ) -> Self {
        Self::with_orientation(
            fixture, selected, rate_only, vertical, transport, device, None,
        )
        .await
    }
    async fn with_orientation(
        fixture: &Fixture,
        selected: bool,
        rate_only: bool,
        vertical: bool,
        transport: Arc<dyn Transport>,
        device: fn(&str, u32, u32, &str) -> DiscoveredDevice,
        orientation: Option<&str>,
    ) -> Self {
        gst::init().unwrap();
        let mut engine = fixture.routed_engine(AudioBackend::Alsa);
        fixture.set_transport(&mut engine, transport);
        let front = device("front", 1920, 1080, if rate_only { "60/1" } else { "30/1" });
        let rear = if rate_only {
            device("rear", 1920, 1080, "30/1")
        } else {
            device("rear", 1280, 720, "30/1")
        };
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        let refuse = Arc::new(parking_lot::Mutex::new(None));
        let next = Arc::clone(&refuse);
        engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            if next.lock().take_if(|target| *target == id).is_some() {
                return Ok(None);
            }
            playable(pipeline, switch, id, index)
        }));
        let params = serde_json::from_value(json!({
            "source_orientation":orientation,
            "pipeline":"v4l_mjpeg","input_id":selected.then_some("front"),"picture_shape":vertical.then_some("vertical"),
            "resolution":"1920x1080","framerate":if rate_only {60}else{30},"locked_size":rate_only.then_some("720x1280"),
            "video_passthrough":"off","failover_rate_policy":"adapt","audio":{"mode":"none"},
            "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
            "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
        })).unwrap();
        let engine = Arc::new(engine);
        engine.start(params).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                engine.known_good_tick();
                if engine.known_good_confirmed().is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("operator start passed the outcome gate");
        Self {
            engine,
            refuse,
            front,
            rear,
        }
    }
    fn lose_front(&self) -> Instant {
        let engine = &self.engine;
        *engine.device_registry_guard() = registry_with_devices(vec![self.rear.clone()]);
        engine.capture_rebind_tick();
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .automatic_failover
            .as_ref()
            .unwrap()
            .since
    }
    /// The mode that the front camera is asked for once it is plugged in again.
    fn asked_again(&self) -> String {
        self.rejoin();
        let inner = self.engine.inner.lock();
        let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
        let build = ctx.builds["front"].leg_build();
        let leg = crate::engine::capture::capture_leg_spec(&build, &self.front).unwrap();
        let caps = leg.elements.iter().find_map(|e| e.prop_value("caps"));
        caps.unwrap().to_owned()
    }
    fn check(&self, id: &str, size: &str, fps: u32) {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().expect("program still live");
        let active = session.active_encode();
        assert_eq!(session.active, id);
        assert_eq!(active.resolution, size);
        assert_eq!(
            active.capture.unwrap().suspension.is_some(),
            id != "front",
            "suspension for {id}"
        );
        assert_eq!(active.framerate, f64::from(fps));
        assert_eq!(
            inner
                .current_params
                .as_ref()
                .unwrap()
                .locked_size
                .as_deref(),
            Some(size)
        );
        if id != "standby" {
            let (w, h) = size.split_once('x').unwrap();
            let builds = &session.rebind.as_ref().unwrap().builds;
            let expected=format!(
                "video/x-raw,format=I420,pixel-aspect-ratio=1/1,width={w},height={h},framerate={fps}/1"
            );
            assert_eq!(builds[id].leg_build().out_caps, expected);
        }
    }

    /// Without the rate that a change sets, the stream would not go back to the front camera.
    fn front_has_25_fps(&mut self) {
        self.front.caps_entries[0].framerates.push("25/1".into());
    }

    fn rejoin(&self) {
        *self.engine.device_registry_guard() =
            registry_with_devices(vec![self.front.clone(), self.rear.clone()]);
        self.engine.settled_rebind_tick();
    }
    async fn restore(&self, fail: bool) {
        self.rejoin();
        if fail {
            *self.refuse.lock() = Some("front");
        }
        self.run_restore().await;
    }
    fn queue_restore(&self) {
        let returned = self
            .engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .rebind
            .as_ref()
            .unwrap()
            .committed_at["front"];
        self.engine
            .rate_adapt_tick_at(returned + Duration::from_secs(3));
    }
    async fn run_restore(&self) {
        self.queue_restore();
        run_pending(&self.engine).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fps_apply_on_backup_keeps_primary_for_restore() {
    let fixture = Fixture::new();
    let mut backup = Backup::start(&fixture, true, false).await;
    backup.front_has_25_fps();
    backup.check("rear", "720x1280", 30);
    let result = backup
        .engine
        .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    backup.check("rear", "720x1280", 25);
    assert_eq!(result.locked_size.as_deref(), Some("1080x1920"));
    backup.restore(false).await;
    backup.check("front", "1080x1920", 25);
    backup.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_source_apply_and_rollback_keep_backup_pixels() {
    for fail in [true, false] {
        let fixture = Fixture::new();
        let backup = Backup::start(&fixture, false, false).await;
        backup.check("rear", "720x1280", 30);
        if fail {
            *backup.refuse.lock() = Some("rear");
        }
        let result = backup
            .engine
            .change_config(serde_json::from_value(json!({"pipeline":"auto"})).unwrap())
            .await
            .unwrap();
        assert_eq!(
            result.phase,
            if fail {
                ConfigChangePhase::Reverted
            } else {
                ConfigChangePhase::Applied
            },
            "{result:?}"
        );
        backup.check("rear", "720x1280", 30);
        backup.restore(false).await;
        backup.check("front", "1080x1920", 30);
        backup.engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_backup_reopen_keeps_camera_routes_on_standby() {
    let fixture = Fixture::new();
    let backup = Backup::start(&fixture, true, false).await;
    backup.rejoin();
    refuse_primary_build(&backup);
    backup.run_restore().await;
    let engine = &backup.engine;
    engine.rate_adapt_tick_at(Instant::now());
    refuse_build(&backup, "rear");
    run_pending(engine).await;
    backup.check("standby", "720x1280", 30);
    *engine.device_registry_guard() = registry_with_devices(vec![backup.rear.clone()]);
    engine.settled_rebind_tick();
    backup.check("rear", "720x1280", 30);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_adapt_build_failure_returns_to_the_working_output() {
    let fixture = Fixture::new();
    let backup = Backup::live(&fixture, true, false, true, Arc::new(StubTransport), device).await;
    let since = backup.lose_front();
    let engine = &backup.engine;
    refuse_build(&backup, "rear");
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(engine).await;
    assert_eq!(on_air(engine).unwrap().1, "1080x1920");
    assert_eq!(engine.inner.lock().session.as_ref().unwrap().active, "rear");
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_restore_keeps_backup_pixels_through_harbor() {
    let fixture = Fixture::new();
    let backup = Backup::start(&fixture, true, false).await;
    backup.check("rear", "720x1280", 30);
    backup.restore(true).await;
    backup.check("standby", "720x1280", 30);
    backup.engine.rate_adapt_tick_at(Instant::now());
    run_pending(&backup.engine).await;
    backup.check("rear", "720x1280", 30);
    backup.run_restore().await;
    backup.check("front", "1080x1920", 30);
    backup.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_only_backup_never_enlarges_restored_lock() {
    let fixture = Fixture::new();
    let backup = Backup::start(&fixture, true, true).await;
    backup.check("rear", "720x1280", 30);
    backup.restore(false).await;
    backup.check("front", "720x1280", 60);
    backup.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_primary_build_keeps_backup_pixels_through_harbor() {
    let fixture = Fixture::new();
    let backup = Backup::start(&fixture, true, false).await;
    backup.check("rear", "720x1280", 30);
    backup.rejoin();
    refuse_primary_build(&backup);
    backup.run_restore().await;
    backup.check("standby", "720x1280", 30);
    backup.engine.rate_adapt_tick_at(Instant::now());
    run_pending(&backup.engine).await;
    backup.check("rear", "720x1280", 30);
    backup.run_restore().await;
    backup.check("front", "1080x1920", 30);
    backup.engine.stop(None).await.unwrap();
}

/// The front camera has a single mode, and it is larger or faster than the backup's. It is asked for
/// that one when it returns, not for the backup's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_a_single_mode_is_reopened_in_it() {
    let mut asked = Vec::new();
    for faster in [false, true] {
        let fixture = Fixture::new();
        let backup = Backup::start(&fixture, true, faster).await;
        asked.push(backup.asked_again());
        backup.run_restore().await;
        backup.engine.stop(None).await.unwrap();
    }
    let own = |fps| format!("image/jpeg,width=1920,height=1080,framerate={fps}/1");
    assert_eq!(asked, [own(30), own(60)]);
}

/// The same after another setting changed on the backup, whose mode the stream still runs in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_a_single_mode_is_reopened_in_it_after_a_change() {
    let fixture = Fixture::new();
    let backup = Backup::start(&fixture, true, false).await;
    let delta = serde_json::from_value(json!({"pipeline":"auto"})).unwrap();
    let result = backup.engine.change_config(delta).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    backup.check("rear", "720x1280", 30);
    let asked = backup.asked_again();
    assert_eq!(asked, "image/jpeg,width=1920,height=1080,framerate=30/1");
    backup.run_restore().await;
    backup.engine.stop(None).await.unwrap();
}

/// The driver of the front camera gives a range of rates. The set one is within it, so the stream
/// goes back to the camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_camera_with_a_range_of_rates() {
    fn ranged(id: &str, w: u32, h: u32, fps: &str) -> DiscoveredDevice {
        if id != "front" {
            return device(id, w, h, fps);
        }
        let caps = format!("image/jpeg,width={w},height={h},framerate=[5/1,60/1]");
        let caps: gst::Caps = caps.parse().unwrap();
        DiscoveredDevice::video(id, id).with_probed_caps(&caps)
    }
    let fixture = Fixture::new();
    let transport = Arc::new(StubTransport);
    let backup = Backup::live(&fixture, true, false, true, transport, ranged).await;
    let since = backup.lose_front();
    let engine = &backup.engine;
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(engine).await;
    backup.check("rear", "720x1280", 30);
    backup.restore(false).await;
    backup.check("front", "1080x1920", 30);
    backup.engine.stop(None).await.unwrap();
}

fn refuse_primary_build(backup: &Backup) {
    refuse_build(backup, "front");
}

fn refuse_build(backup: &Backup, camera: &'static str) {
    let fail = AtomicBool::new(true);
    backup
        .engine
        .set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            if id == camera && fail.swap(false, Ordering::SeqCst) {
                return Err(EngineError::Internal(format!("{camera} build refused")));
            }
            playable(pipeline, switch, id, index)
        }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_after_rate_only_restore_uses_the_primary_not_a_previous_backup_edit() {
    let fixture = Fixture::new();
    let mut backup = Backup::start(&fixture, true, true).await;
    backup.front_has_25_fps();
    let delta = serde_json::from_value(json!({"framerate":25})).unwrap();
    assert_eq!(
        backup.engine.change_config(delta).await.unwrap().phase,
        ConfigChangePhase::Applied
    );
    backup.restore(false).await;
    backup.check("front", "720x1280", 25);
    refuse_primary_build(&backup);
    assert_eq!(
        backup
            .engine
            .change_config(serde_json::from_value(json!({"framerate":30})).unwrap())
            .await
            .unwrap()
            .phase,
        ConfigChangePhase::Reverted
    );
    backup.check("front", "720x1280", 25);
    backup.engine.stop(None).await.unwrap();
}

#[path = "apply_recovery.rs"]
mod capture_failover_matrix;

#[path = "orientation_recovery.rs"]
mod orientation_recovery;
