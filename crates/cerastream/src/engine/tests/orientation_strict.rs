use super::super::recorded_camera::{check_program, record, Recording};
use super::*;
use cerastream_ipc::messages::ConfigChangePhase;
use serde_json::json;
use std::sync::OnceLock;

#[path = "orientation_replacement.rs"]
mod replacement;

#[path = "orientation_matrix.rs"]
mod matrix;

#[path = "orientation_family.rs"]
mod family;

#[path = "orientation_own_size.rs"]
mod own_size;

#[path = "camera_pictures.rs"]
pub(super) mod camera_pictures;

pub(super) static MODES: OnceLock<Vec<Recording>> = OnceLock::new();
static REAR: OnceLock<(u32, u32)> = OnceLock::new();
/// The only frame rate of the camera `rear`, instead of the 30 of every other one.
static REAR_RATE: OnceLock<u32> = OnceLock::new();
/// The same for the next camera that has its number, once it `REPLACED` this one.
static NEXT_REAR_RATE: OnceLock<u32> = OnceLock::new();
static REPLACED: AtomicBool = AtomicBool::new(false);
/// The lowest and the highest rate of that camera, if its driver gives a range. It can send every one between.
static REAR_RANGE: OnceLock<(u32, u32)> = OnceLock::new();
/// The only sizes of the camera, instead of the usual ones.
static OWN: OnceLock<&[(u32, u32)]> = OnceLock::new();
/// A size that it lacks for now, because its port is too slow.
static TOO_FAST: parking_lot::Mutex<Option<(u32, u32)>> = parking_lot::Mutex::new(None);
/// One more mode of that camera, at a frame rate that cannot be set.
static ODD: OnceLock<(u32, u32, u32)> = OnceLock::new();
static LOST: AtomicBool = AtomicBool::new(false);
/// The cameras that are unplugged, whatever discovery lists. None of them can be opened.
static GONE: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
/// What happens as a camera is opened for the given time from now on.
type AtOpen = (String, usize, Box<dyn FnOnce() + Send>);
static AT_OPEN: parking_lot::Mutex<Vec<AtOpen>> = parking_lot::Mutex::new(Vec::new());
/// What happens as a camera is closed the next time.
type AtClose = (String, Box<dyn FnOnce() + Send>);
static AT_CLOSE: parking_lot::Mutex<Vec<AtClose>> = parking_lot::Mutex::new(Vec::new());
/// Every open of a camera, for a check or for the program.
static OPENED: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
/// The cameras that send nothing, also the one that is open.
static SILENT: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

/// The camera `id` sends no pictures while it is one of the [`SILENT`] ones.
pub(super) fn can_fall_silent(source: &gst::Element, id: &str) {
    let id = id.to_owned();
    let pad = source.static_pad("src").unwrap();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        if SILENT.lock().contains(&id) {
            gst::PadProbeReturn::Drop
        } else {
            gst::PadProbeReturn::Ok
        }
    })
    .unwrap();
}

/// The engine opens the camera `id`: first to check it, then for the program. Whether it is there.
pub(super) fn opens(id: &str) -> bool {
    OPENED.lock().push(id.into());
    let due = {
        let mut waiting = AT_OPEN.lock();
        let own = waiting.iter().position(|(own, ..)| own == id);
        own.and_then(|at| {
            waiting[at].1 -= 1;
            (waiting[at].1 == 0).then(|| waiting.remove(at).2)
        })
    };
    if let Some(happens) = due {
        happens();
    }
    !GONE.lock().iter().any(|own| own == id)
}

/// The engine closes the camera `id`.
pub(super) fn closes(id: &str) {
    let due = {
        let mut waiting = AT_CLOSE.lock();
        let own = waiting.iter().position(|(own, _)| own == id);
        own.map(|at| waiting.remove(at).1)
    };
    if let Some(happens) = due {
        happens();
    }
}

pub(super) fn rate_of(id: &str) -> u32 {
    let next = NEXT_REAR_RATE.get();
    let next = next.filter(|_| REPLACED.load(Ordering::SeqCst));
    let own = next.or(REAR_RATE.get()).filter(|_| id == "rear");
    own.copied().unwrap_or(30)
}

/// The rates that the driver of the camera lists.
fn rates_of(id: &str) -> String {
    let range = REAR_RANGE.get().filter(|_| id == "rear");
    range.map_or_else(
        || format!("{}/1", rate_of(id)),
        |(min, max)| format!("[{min}/1,{max}/1]"),
    )
}

static PORTRAIT_RATES: OnceLock<[&str; 2]> = OnceLock::new();

pub(super) fn native(id: &str) -> String {
    if let Some(rates) = PORTRAIT_RATES.get().filter(|_| id == "front") {
        return rates
            .iter()
            .map(|fps| format!("image/jpeg,width=1080,height=1920,framerate={fps}"))
            .collect::<Vec<_>>()
            .join(";");
    }
    if matrix::FAIL_NEXT.lock().as_deref() == Some(id) {
        matrix::FAIL_NEXT.lock().take();
        return "image/jpeg,width=320,height=240,framerate=30/1".into();
    }
    if let Some(sizes) = OWN.get().filter(|_| id != "rear" || REAR.get().is_none()) {
        let too_fast = *TOO_FAST.lock();
        return sizes
            .iter()
            .filter(|size| too_fast != Some(**size))
            .map(|(w, h)| format!("image/jpeg,width={w},height={h},framerate=30/1"))
            .chain(
                ODD.get().map(|(w, h, fps)| {
                    format!("image/jpeg,width={w},height={h},framerate={fps}/1")
                }),
            )
            .collect::<Vec<_>>()
            .join(";");
    }
    if id == "rear" && matrix::DUAL.load(Ordering::SeqCst) {
        return "image/jpeg,width=1280,height=720,framerate=30/1;image/jpeg,width=1080,height=1920,framerate=30/1".into();
    }
    if matches!(id, "rear" | "backup") {
        let (w, h) = if LOST.load(Ordering::SeqCst) {
            (320, 240)
        } else {
            *REAR.get().unwrap()
        };
        format!("image/jpeg,width={w},height={h},framerate={}", rates_of(id))
    } else {
        "image/jpeg,width=1080,height=1920,framerate=30/1;image/jpeg,width=1920,height=1080,framerate=30/1".into()
    }
}

fn device(id: &str, serial: &str, sizes: &[(u32, u32)]) -> DiscoveredDevice {
    let rate = format!("{}/1", rate_of(id));
    let mut camera = DiscoveredDevice::video(id, id).with_caps_entries(
        sizes
            .iter()
            .map(|&(w, h)| CapsEntry::new("image/jpeg").dims(w, h).framerate(&rate))
            .chain(ODD.get().filter(|_| id != "rear").map(|(w, h, fps)| {
                let odd = CapsEntry::new("image/jpeg").dims(*w, *h);
                odd.framerate(&format!("{fps}/1"))
            }))
            .collect(),
    );
    if REAR_RANGE.get().is_some() && id == "rear" {
        camera = camera.with_probed_caps(&native(id).parse::<gst::Caps>().unwrap());
    }
    camera.serial = Some(serial.into());
    camera
}
const BOTH: [(u32, u32); 2] = [(1080, 1920), (1920, 1080)];

async fn start(fixture: &Fixture, rear: (u32, u32)) -> (Arc<Engine>, DiscoveredDevice) {
    start_with(fixture, "rear", rear).await
}

async fn start_with(
    fixture: &Fixture,
    backup_id: &str,
    rear: (u32, u32),
) -> (Arc<Engine>, DiscoveredDevice) {
    REAR.set(rear).unwrap();
    recordings();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let front = device("front", "serial-A", &BOTH);
    let rear = device(backup_id, "serial-B", &[rear]);
    *engine.device_registry_guard() = registry_with_devices(vec![front, rear.clone()]);
    let engine = Arc::new(engine);
    launch(&engine, "portrait").await;
    check(&engine, "front", (1080, 1920)).await;
    (engine, rear)
}

fn recordings() {
    record_sizes(&[(1080, 1920), (1920, 1080), (1280, 720), (320, 240)]);
}

fn record_sizes(sizes: &[(u32, u32)]) {
    // A rate that the camera lacks links as well. It refuses once it is opened.
    let mut rates = std::collections::BTreeSet::from([25, 30, rate_of("rear")]);
    rates.extend(NEXT_REAR_RATE.get());
    let modes = rates.iter().flat_map(|rate| {
        sizes.iter().map(move |(w, h)| {
            record(
                &format!(
                    "video/x-raw,format=I420,width={w},height={h},framerate={rate}/1 ! jpegenc"
                ),
                1,
            )
        })
    });
    MODES.set(modes.collect()).unwrap();
}

async fn launch(engine: &Arc<Engine>, direction: &str) {
    launch_as(
        engine,
        json!({"pipeline":"v4l_mjpeg","source_orientation":direction}),
    )
    .await;
}

async fn launch_as(engine: &Arc<Engine>, choice: serde_json::Value) {
    let mut params = json!({
        "input_id":"front","picture_shape":"vertical",
        "resolution":"1920x1080","framerate":30,"video_passthrough":"off","failover_rate_policy":"adapt",
        "audio":{"mode":"none"},"srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
    });
    params
        .as_object_mut()
        .unwrap()
        .extend(choice.as_object().unwrap().clone());
    engine
        .start(serde_json::from_value(params).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            engine.known_good_tick();
            if engine.known_good_confirmed().is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn check(engine: &Engine, id: &str, size: (u32, u32)) {
    check_output(engine, id, size, "1080x1920").await
}

async fn check_output(engine: &Engine, id: &str, size: (u32, u32), output: &str) {
    let mode = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mode = {
                let inner = engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                assert_eq!(session.active, id);
                assert_eq!(session.encode_resolution, output);
                session
                    .legs
                    .iter()
                    .find(|l| l.id == id && l.is_capture)
                    .and_then(crate::engine::session_switch::negotiated_capture_mode)
            };
            if let Some(mode) = mode {
                break mode;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let rate = f64::from(rate_of(id));
    assert_eq!(mode, (size.0, size.1, rate), "{id} negotiated source pad");
    let active = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .active_encode();
    let reported = active.capture.unwrap().active_source.unwrap();
    assert_eq!(reported.input_id, id);
    assert_eq!((reported.width, reported.height, reported.framerate), mode);
}

async fn check_jpeg(engine: &Engine, id: &str, size: (u32, u32), output: &str, rate: i32) {
    check_output(engine, id, size, output).await;
    let (media, _, _, fps) = matrix::pad(engine, id).unwrap();
    assert_eq!(media, "image/jpeg");
    assert_eq!(fps, gst::Fraction::new(rate_of(id).try_into().unwrap(), 1));
    check_program(engine, output, rate);
}

async fn switch(engine: &Engine, id: &str) {
    engine
        .switch_input(SwitchInputParams {
            input_id: id.into(),
            mode: InputMode::Manual,
        })
        .await
        .unwrap();
}
async fn apply(engine: &Engine, delta: serde_json::Value) {
    let result = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    assert_eq!(result.locked_size.as_deref(), Some("1080x1920"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_strict_source_apply_opens_720p_and_never_the_ball() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start(&fixture, (1280, 720)).await;
    apply(&engine, json!({"input_id":"rear"})).await;
    check(&engine, "rear", (1280, 720)).await;
    super::super::live_apply_camera_return::rebuild(&engine).await;
    check(&engine, "rear", (1280, 720)).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_strict_manual_pick_keeps_720p_through_rebuild() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start(&fixture, (1280, 720)).await;
    switch(&engine, "rear").await;
    check(&engine, "rear", (1280, 720)).await;
    apply(&engine, json!({"framerate":30})).await;
    check(&engine, "rear", (1280, 720)).await;
    super::super::live_apply_camera_return::rebuild(&engine).await;
    check(&engine, "rear", (1280, 720)).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_strict_rejoin_keeps_serial_a_after_apply_on_b() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, rear) = start(&fixture, (1920, 1080)).await;
    switch(&engine, "rear").await;
    *engine.device_registry_guard() = registry_with(rear.clone());
    engine.capture_rebind_tick();
    let returned = device("renumbered", "serial-A", &BOTH);
    *engine.device_registry_guard() = registry_with_devices(vec![rear.clone(), returned.clone()]);
    engine.settled_rebind_tick();
    let rejoined = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = engine
                .inner
                .lock()
                .session
                .as_ref()
                .unwrap()
                .legs
                .iter()
                .find(|l| l.id == "renumbered")
                .and_then(crate::engine::session_switch::negotiated_capture_mode);
            if let Some(mode) = current {
                break mode;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rejoined, (1080, 1920, 30.0));
    apply(&engine, json!({"framerate":30})).await;
    check(&engine, "rear", (1920, 1080)).await;
    switch(&engine, "renumbered").await;
    check(&engine, "renumbered", (1080, 1920)).await;
    switch(&engine, "rear").await;
    *engine.device_registry_guard() =
        registry_with_devices(vec![rear, returned, device("front", "serial-C", &BOTH)]);
    apply(&engine, json!({"framerate":30})).await;
    switch(&engine, "front").await;
    check(&engine, "front", (1920, 1080)).await;
    switch(&engine, "renumbered").await;
    check(&engine, "renumbered", (1080, 1920)).await;
    engine.stop(None).await.unwrap();
}

async fn retime_portrait() {
    const PORTRAIT: &[(u32, u32)] = &[(1080, 1920)];
    OWN.set(PORTRAIT).unwrap();
    record_sizes(if ODD.get().is_some() { &BOTH } else { PORTRAIT });
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(device("front", "serial-A", PORTRAIT));
    let engine = Arc::new(engine);
    launch(&engine, "portrait").await;
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 30).await;
    apply(&engine, json!({"framerate":25})).await;
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 25).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_stays_at_30_when_only_landscape_offers_25() {
    if isolated() {
        ODD.set((1920, 1080, 25)).unwrap();
        retime_portrait().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_stays_at_30_when_no_mode_offers_25() {
    if isolated() {
        retime_portrait().await;
    }
}

async fn retime_unshaped_portrait(resolution: Option<&str>) {
    const PORTRAIT: &[(u32, u32)] = &[(1080, 1920)];
    OWN.set(PORTRAIT).unwrap();
    MODES
        .set(vec![record(
            "video/x-raw,format=I420,width=1080,height=1920,framerate=30/1 ! jpegenc",
            1,
        )])
        .unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(device("front", "serial-A", PORTRAIT));
    let engine = Arc::new(engine);
    launch_as(
        &engine,
        json!({
            "pipeline":"v4l_mjpeg","source_orientation":"portrait",
            "resolution":resolution,"picture_shape":null
        }),
    )
    .await;
    check_jpeg(&engine, "front", (1080, 1920), "1920x1080", 30).await;

    let result = engine
        .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    assert_eq!(result.locked_size, None);
    check_jpeg(&engine, "front", (1080, 1920), "1920x1080", 25).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_retime_keeps_default_landscape_output_without_shape() {
    if isolated() {
        retime_unshaped_portrait(None).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_retime_keeps_explicit_landscape_output_without_shape() {
    if isolated() {
        retime_unshaped_portrait(Some("1920x1080")).await;
    }
}

async fn portrait_rate_offer(extra: &'static str, expected: i32) {
    let rates = ["30/1", extra];
    PORTRAIT_RATES.set(rates).unwrap();
    let recordings = rates.map(|fps| {
        record(
            &format!("video/x-raw,format=I420,width=1080,height=1920,framerate={fps} ! jpegenc"),
            1,
        )
    });
    MODES.set(Vec::from(recordings)).unwrap();
    let entries = rates.map(|fps| CapsEntry::new("image/jpeg").dims(1080, 1920).framerate(fps));
    let front = device("front", "serial-A", &[]).with_caps_entries(Vec::from(entries));
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(front);
    let engine = Arc::new(engine);
    launch(&engine, "portrait").await;
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 30).await;
    apply(&engine, json!({"framerate":25})).await;
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().active,
        "front"
    );
    let fps = gst::Fraction::new(expected, 1);
    assert_eq!(
        matrix::pad(&engine, "front"),
        Some(("image/jpeg".into(), 1080, 1920, fps))
    );
    check_program(&engine, "1080x1920", 25);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_keeps_30_when_the_other_interval_exceeds_25() {
    if isolated() {
        portrait_rate_offer("10000000/399999", 30).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_uses_native_25_when_offered() {
    if isolated() {
        portrait_rate_offer("25/1", 25).await;
    }
}

fn check_returned_portrait(engine: &Engine) {
    assert_eq!(
        matrix::pad(engine, "front"),
        Some(("image/jpeg".into(), 1080, 1920, gst::Fraction::new(30, 1)))
    );
    let inner = engine.inner.lock();
    let pick = inner.cameras().pick().unwrap().camera().unwrap();
    assert_eq!(pick.serial.as_deref(), Some("serial-A"));
    assert!(inner.cameras().lost().is_empty());
}

async fn portrait_beside_rear(fixture: &Fixture) -> (Arc<Engine>, DiscoveredDevice) {
    const PORTRAIT: &[(u32, u32)] = &[(1080, 1920)];
    const HD: (u32, u32) = (1280, 720);
    OWN.set(PORTRAIT).unwrap();
    ODD.set((1920, 1080, 25)).unwrap();
    REAR.set(HD).unwrap();
    record_sizes(&[(1080, 1920), (1920, 1080), HD]);
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let front = device("front", "serial-A", PORTRAIT);
    let rear = device("rear", "serial-B", &[HD]);
    let both = vec![front.clone(), rear.clone()];
    *engine.device_registry_guard() = registry_with_devices(both.clone());
    let engine = Arc::new(engine);
    launch_as(
        &engine,
        json!({"pipeline":"v4l_mjpeg","source_orientation":"portrait","failover_rate_policy":"retime"}),
    )
    .await;
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 30).await;
    apply(&engine, json!({"framerate":25})).await;
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 25).await;
    *engine.device_registry_guard() = registry_with(rear);
    engine.capture_rebind_tick();
    check_jpeg(&engine, "rear", HD, "1080x1920", 25).await;
    assert!(matrix::pad(&engine, "front").is_none());

    *engine.device_registry_guard() = registry_with_devices(both);
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while matrix::pad(&engine, "front").is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("front must negotiate again beside rear");
    check_returned_portrait(&engine);
    check_jpeg(&engine, "rear", HD, "1080x1920", 25).await;
    (engine, front)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retimed_portrait_waits_past_dwell_then_takes_over_on_rear_loss() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, front) = portrait_beside_rear(&fixture).await;
    own_size::after_a_while(&engine);
    check_jpeg(&engine, "rear", (1280, 720), "1080x1920", 25).await;
    check_returned_portrait(&engine);
    *engine.device_registry_guard() = registry_with(front);
    engine.capture_rebind_tick();
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 25).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_switch_selects_rejoined_portrait_while_rear_works() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = portrait_beside_rear(&fixture).await;
    switch(&engine, "front").await;
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 25).await;
    own_size::after_a_while(&engine);
    check_jpeg(&engine, "front", (1080, 1920), "1080x1920", 25).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_strict_impossible_target_refuses_before_teardown() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start(&fixture, (1280, 720)).await;
    let graph = || {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .pipeline
            .clone()
    };
    let before = graph();
    let opens = OPENS.load(Ordering::SeqCst);
    let result = engine
        .change_config(serde_json::from_value(json!({"input_id":"rear","framerate":25})).unwrap())
        .await;
    assert!(
        matches!(result, Err(EngineError::CaptureUnavailable { .. })),
        "{result:?}"
    );
    assert_eq!(graph(), before);
    assert_eq!(OPENS.load(Ordering::SeqCst), opens);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_strict_probe_loss_rolls_back_instead_of_applying_a_pattern() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start(&fixture, (1920, 1080)).await;
    LOST.store(true, Ordering::SeqCst);
    let result = engine
        .change_config(serde_json::from_value(json!({"input_id":"rear"})).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    check(&engine, "front", (1080, 1920)).await;
    engine.stop(None).await.unwrap();
}
