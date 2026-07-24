//! Capture-leg resilience — characterization + behavior tests (Todo 35, L6).
//!
//! The FIRST test is a CHARACTERIZATION of the CURRENT (pre-fix) behavior. It
//! reproduces the fatal-signal-less-leg bug from
//! `device-stability-wrapup/learnings.md:1339-1349`: the engine splices one
//! capture leg per discovered video device onto a shared `fallbackswitch`, then
//! sets the WHOLE pipeline to PLAYING in one shot (`engine/lifecycle.rs`). A
//! signal-less HDMI leg's `v4l2src` fails caps negotiation (`not-negotiated
//! (-4)`) at the PLAYING transition — and because the transition is atomic across
//! every leg, that ONE leg's failure takes the whole graph down: the pipeline
//! never reaches PLAYING and the entire start fails, even though every other leg
//! (and the test-pattern fallback) was healthy.
//!
//! The remaining tests prove the fix (the pure `plan_capture_start` policy and
//! the probe-before-splice degrade path): a signal-less leg DEGRADES to a
//! placeholder when at least one other leg can play, while an only-source-missing
//! start keeps the typed failure. Mid-stream vanish → return rejoin is exercised
//! against the hotplug registry with fake device events.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::config::Config;
use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, NullSink};
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::{EngineError, ProcessErrorCode};
use cerastream_ipc::events::{Event, EventEnvelope};
use cerastream_ipc::messages::{
    BalancerAlgorithm, BitrateConfig as IpcBitrate, InputMode, SrtConfig, StartParams, StreamState,
    SwitchInputParams, VideoPassthrough,
};
use cerastream_ipc::EventBus;
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

use super::capture::RealizedCaptureLeg;
use super::{Engine, Session, OUTPUT_CAPS};

/// The program output caps every leg is reconciled to (mirrors [`super::OUTPUT_CAPS`]).
const CAPS: &str = "video/x-raw,format=I420,width=320,height=240,framerate=30/1";

/// Build a `fallbackswitch` fed into a `fakesink`, the minimal stand-in for the
/// engine's switched program graph. Returns `None` when `fallbackswitch` is not
/// registered (the plugin is absent in this environment) so the caller can skip.
fn switch_pipeline() -> Option<(gst::Pipeline, gst::Element)> {
    let pipeline = gst::Pipeline::new();
    let switch = gst::ElementFactory::make("fallbackswitch").build().ok()?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .ok()?;
    pipeline.add_many([&switch, &sink]).ok()?;
    switch.link(&sink).ok()?;
    Some((pipeline, switch))
}

/// A `videotestsrc` leg reconciled to [`CAPS`] — a leg that reaches PLAYING
/// cleanly. Mirrors the shape of the engine's `pipeline::build_leg`.
fn playable_leg(pipeline: &gst::Pipeline, switch: &gst::Element, index: u32) {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .expect("videotestsrc is a core element");
    let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let scale = gst::ElementFactory::make("videoscale").build().unwrap();
    let rate = gst::ElementFactory::make("videorate").build().unwrap();
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", gst::Caps::from_str(CAPS).unwrap())
        .build()
        .unwrap();
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    let chain = [&src, &convert, &scale, &rate, &capsfilter, &queue];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    link_into_switch(switch, &queue, index);
}

/// A leg standing in for a signal-less capture device: a `v4l2src` pointed at a
/// node that does not exist. It links cleanly (v4l2src's src pad negotiates
/// lazily) but fails at the PLAYING transition when it cannot open the node — the
/// same links-fine/fails-at-state-change shape as the real signal-less HDMI
/// `v4l2src` `not-negotiated (-4)`. Returns `false` when `v4l2src` is not
/// registered so the caller can skip.
fn signal_less_leg(pipeline: &gst::Pipeline, switch: &gst::Element, index: u32) -> bool {
    let Ok(src) = gst::ElementFactory::make("v4l2src")
        .property("device", "/dev/cerastream-nonexistent-capture")
        .build()
    else {
        return false;
    };
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    let chain = [&src, &queue];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    link_into_switch(switch, &queue, index);
    true
}

fn link_into_switch(switch: &gst::Element, tail: &gst::Element, index: u32) {
    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .expect("fallbackswitch grants a sink pad");
    sink_pad.set_property("priority", index);
    tail.static_pad("src")
        .expect("queue src pad")
        .link(&sink_pad)
        .expect("link leg tail into switch");
}

/// Bring `pipeline` to PLAYING and report whether it actually reached it within
/// the bound — the same success test [`Engine::start_impl`] applies.
fn reaches_playing(pipeline: &gst::Pipeline) -> bool {
    if pipeline.set_state(gst::State::Playing).is_err() {
        let _ = pipeline.set_state(gst::State::Null);
        return false;
    }
    let (res, cur, _) = pipeline.state(gst::ClockTime::from_seconds(3));
    let ok = res.is_ok() && cur == gst::State::Playing;
    let _ = pipeline.set_state(gst::State::Null);
    ok
}

/// CHARACTERIZATION (expected CURRENT behavior — pre-fix): a single signal-less
/// capture leg is FATAL to the whole switched pipeline. A healthy leg alone
/// reaches PLAYING; adding one `not-negotiated` leg to the SAME `fallbackswitch`
/// makes the entire pipeline miss PLAYING — the exact fatal-at-PLAYING failure
/// the engine's atomic transition turns into a whole-start failure. This test
/// documents the bug so the fix has a regression anchor proving it was real.
#[test]
fn characterization_signal_less_leg_is_fatal_to_whole_pipeline_current_behavior() {
    if gst::init().is_err() {
        eprintln!("SKIP capture-resilience characterization: gstreamer init failed");
        return;
    }
    let Some((healthy, switch)) = switch_pipeline() else {
        eprintln!("SKIP capture-resilience characterization: fallbackswitch unavailable");
        return;
    };
    // Control: a lone healthy leg reaches PLAYING.
    playable_leg(&healthy, &switch, 0);
    assert!(
        reaches_playing(&healthy),
        "a healthy test-pattern leg alone must reach PLAYING",
    );

    // The bug: the SAME healthy leg plus one signal-less leg on the shared
    // switch never reaches PLAYING — the one bad leg is fatal to the whole graph.
    let Some((mixed, switch)) = switch_pipeline() else {
        return;
    };
    playable_leg(&mixed, &switch, 0);
    if !signal_less_leg(&mixed, &switch, 1) {
        eprintln!("SKIP capture-resilience characterization: v4l2src unavailable");
        let _ = mixed.set_state(gst::State::Null);
        return;
    }
    assert!(
        !reaches_playing(&mixed),
        "CHARACTERIZATION: a single signal-less leg is fatal — the whole \
         pipeline fails PLAYING even though the healthy leg is fine (the bug \
         Todo 35 fixes by degrading the dead leg instead of failing the start)",
    );
}

// === behavior tests (the fix) ===

/// Realize a playable capture leg for the test leg-realizer: a `videotestsrc`
/// chain reconciled to the program output caps, spliced onto the live switch. It
/// stands in for a real device that reaches PLAYING, hardware-free, so the
/// degrade/rebind paths run in CI.
fn realize_fake_playable(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    index: usize,
) -> Result<RealizedCaptureLeg, EngineError> {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .map_err(|e| EngineError::Internal(format!("videotestsrc: {e}")))?;
    let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let scale = gst::ElementFactory::make("videoscale").build().unwrap();
    let rate = gst::ElementFactory::make("videorate").build().unwrap();
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", gst::Caps::from_str(OUTPUT_CAPS).unwrap())
        .build()
        .unwrap();
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    let elements = vec![src, convert, scale, rate, capsfilter, queue];
    pipeline
        .add_many(elements.iter())
        .map_err(|e| EngineError::Internal(format!("add fake leg: {e}")))?;
    gst::Element::link_many(elements.iter())
        .map_err(|e| EngineError::Internal(format!("link fake leg: {e}")))?;
    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| EngineError::Internal("switch denied a sink pad".to_string()))?;
    sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
    elements
        .last()
        .unwrap()
        .static_pad("src")
        .unwrap()
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link fake leg into switch: {e}")))?;
    Ok(RealizedCaptureLeg { sink_pad, elements })
}

/// A leg-realizer keyed by device id: ids in `signal_less` return `Ok(None)`
/// (degrade), every other id realizes a playable stand-in leg.
fn realizer_marking(signal_less: &'static [&'static str]) -> Arc<super::LegRealizer> {
    Arc::new(move |pipeline, switch, id, index| {
        if signal_less.contains(&id) {
            Ok(None)
        } else {
            realize_fake_playable(pipeline, switch, index).map(Some)
        }
    })
}

fn registry(devices: Vec<DiscoveredDevice>) -> DeviceRegistry {
    let mut r = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    for d in devices {
        r.observe_added(d, now);
    }
    r.flush(now);
    r
}

/// A video device carrying USB vendor/product ids, so `stable_identity` yields a
/// reboot-stable `usb:<vid>:<pid>` handle. Two nodes with the SAME vid/pid but
/// different paths are the same hardware renumbered — the Todo 36 rebind case.
fn video_with_ids(display_name: &str, path: &str, vid: &str, pid: &str) -> DiscoveredDevice {
    let mut d = DiscoveredDevice::video(display_name, path);
    d.platform_hints.vendor_id = Some(vid.to_string());
    d.platform_hints.product_id = Some(pid.to_string());
    d
}

fn capture_start_params() -> StartParams {
    StartParams {
        pipeline: "auto".to_string(),
        srt: SrtConfig {
            host: "127.0.0.1".to_string(),
            port: 9000,
            streamid: None,
            latency_ms: 200,
            latency_max_ms: None,
            reduced_packet_size: None,
            fec: None,
            receiver_supports_fec: false,
        },
        bitrate: IpcBitrate {
            min_bitrate: 500,
            max_bitrate: 6000,
            balancer: BalancerAlgorithm::Adaptive,
        },
        input_id: None,
        codec: None,
        resolution: None,
        framerate: None,
        audio: None,
        video_passthrough: Some(VideoPassthrough::Off),
    }
}

fn drain_error_reasons(
    rx: &mut tokio::sync::broadcast::Receiver<Arc<EventEnvelope>>,
) -> Vec<String> {
    let mut reasons = Vec::new();
    while let Ok(env) = rx.try_recv() {
        if let Event::Error {
            reason: Some(reason),
            ..
        } = &env.params
        {
            reasons.push(reason.clone());
        }
    }
    reasons
}

/// A signal-less capture leg no longer fails the start when another leg can play:
/// the HDMI leg degrades, the USB leg carries the stream, and the build returns a
/// session (the exact scenario the characterization proved was fatal before).
#[test]
fn signal_less_start_survives_degraded_with_a_playable_leg() {
    if gst::init().is_err() {
        eprintln!("SKIP signal_less_start_survives: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&["hdmi"]));
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("USB Capture", "usb"),
        DiscoveredDevice::video("HDMI", "hdmi"),
    ]);

    let mut session = engine
        .build_session(&capture_start_params())
        .expect("a signal-less leg degrades instead of failing the start");

    assert!(
        session.degraded_inputs.iter().any(|d| d == "hdmi"),
        "the signal-less HDMI leg is recorded degraded",
    );
    assert!(
        session.legs.iter().any(|l| l.id == "usb" && l.is_capture),
        "the playable USB leg carries the stream",
    );
    assert!(
        !session.legs.iter().any(|l| l.id == "hdmi"),
        "the signal-less leg is not spliced into the graph",
    );
    let _ = session.pipeline.set_state(gst::State::Null);
    session.teardown();
}

/// The negative case (semantics preserved): when the ONLY requested source is
/// signal-less and no other capture leg can play, the start still fails with the
/// typed `capture-source-unavailable` error — the degraded policy does NOT apply.
#[test]
fn only_source_missing_keeps_the_typed_start_failure() {
    if gst::init().is_err() {
        eprintln!("SKIP only_source_missing: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&["hdmi"]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("HDMI", "hdmi")]);

    match engine.build_session(&capture_start_params()) {
        Err(EngineError::ParamsInvalid(msg)) => assert!(
            msg.contains("capture-source-unavailable"),
            "typed capture-source-unavailable, got: {msg}",
        ),
        Err(other) => panic!("expected a typed ParamsInvalid, got {other:?}"),
        Ok(_) => panic!("only-source-missing must NOT build a session"),
    }
}

#[test]
fn selected_capture_build_error_is_fatal_with_a_playable_fallback() {
    if gst::init().is_err() {
        eprintln!("SKIP selected_capture_build_error: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        if id == "selected" {
            Err(EngineError::Internal(
                "selected device is incompatible".to_string(),
            ))
        } else {
            realize_fake_playable(pipeline, switch, index).map(Some)
        }
    }));
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("Raw fallback", "fallback"),
        DiscoveredDevice::video("Selected MJPEG", "selected"),
    ]);
    let mut params = capture_start_params();
    params.pipeline = "usb_mjpeg".to_string();
    params.input_id = Some("selected".to_string());

    match engine.build_session(&params) {
        Err(EngineError::Internal(message)) => {
            assert_eq!(message, "selected device is incompatible");
        }
        Err(other) => panic!("expected selected-device build error, got {other:?}"),
        Ok(_) => panic!("an explicitly selected broken device must fail the start"),
    }
}

#[test]
fn missing_selected_device_remains_a_typed_start_failure() {
    if gst::init().is_err() {
        eprintln!("SKIP missing_selected_device: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("Fallback", "fallback")]);
    let mut params = capture_start_params();
    params.pipeline = "usb_mjpeg".to_string();
    params.input_id = Some("missing".to_string());

    match engine.build_session(&params) {
        Err(EngineError::DeviceNotFound(id)) => assert_eq!(id, "missing"),
        Err(other) => panic!("expected device-not-found, got {other:?}"),
        Ok(_) => panic!("a missing selected device must fail the start"),
    }
}

/// Mid-stream: a device that vanishes is torn down (degraded), and when it
/// returns and probes playable it rejoins — driven by fake hotplug registry
/// states through `capture_rebind_tick`, with the degraded/rejoin notices
/// published on the event bus.
#[test]
fn mid_stream_vanish_then_return_rejoins_the_leg() {
    if gst::init().is_err() {
        eprintln!("SKIP mid_stream_vanish_then_return: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    let mut rx = bus.subscribe();
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);

    let session = engine
        .build_session(&capture_start_params())
        .expect("a playable capture start builds");
    assert!(session.legs.iter().any(|l| l.id == "usb" && l.is_capture));
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.state = StreamState::Streaming;
    }

    // The USB device vanishes: its leg is torn down and recorded degraded.
    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            !session.legs.iter().any(|l| l.id == "usb"),
            "the vanished leg is torn down",
        );
        assert!(
            session.degraded_inputs.iter().any(|d| d == "usb"),
            "the vanished device is recorded degraded",
        );
    }
    let vanish_notices = drain_error_reasons(&mut rx);
    assert!(
        vanish_notices
            .iter()
            .any(|r| r.contains("usb") && r.contains("vanished")),
        "a degraded notice names the vanished input, got: {vanish_notices:?}",
    );

    // The USB device returns and probes playable: the leg rejoins.
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            session.legs.iter().any(|l| l.id == "usb" && l.is_capture),
            "the returned device rejoins as a live leg",
        );
        assert!(
            !session.degraded_inputs.iter().any(|d| d == "usb"),
            "the rejoined device is no longer degraded",
        );
    }
    let rejoin_notices = drain_error_reasons(&mut rx);
    assert!(
        rejoin_notices
            .iter()
            .any(|r| r.contains("usb") && r.contains("rejoined")),
        "a rejoin notice names the returned input, got: {rejoin_notices:?}",
    );

    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
    }
}

/// Todo 36: the operator's original source, after it vanishes mid-stream and
/// returns under the SAME id, is re-promoted to active — not left on the fallback
/// leg the degrade failed over to.
#[test]
fn same_id_rejoin_repromotes_to_active() {
    if gst::init().is_err() {
        eprintln!("SKIP same_id_rejoin_repromotes: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    let session = engine
        .build_session(&capture_start_params())
        .expect("a playable capture start builds");
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.state = StreamState::Streaming;
    }

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();
    assert_ne!(
        engine.inner.lock().session.as_ref().unwrap().active,
        "usb",
        "the vanished source is no longer the active leg (failed over)",
    );

    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    engine.capture_rebind_tick();
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().active,
        "usb",
        "the operator's original source is re-promoted to active on return",
    );

    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
    }
}

/// Todo 36: a renumbered replug — the operator's source returns under a NEW engine
/// id (`/dev/video1`→`/dev/video2`) but the SAME reboot-stable identity — rejoins
/// AND is re-promoted to active, matched by stable identity not node path.
#[test]
fn renumbered_rejoin_repromotes_to_active() {
    if gst::init().is_err() {
        eprintln!("SKIP renumbered_rejoin_repromotes: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() = registry(vec![video_with_ids(
        "USB Capture",
        "/dev/video1",
        "0x19f7",
        "0x0080",
    )]);
    let session = engine
        .build_session(&capture_start_params())
        .expect("a playable capture start builds");
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.state = StreamState::Streaming;
    }

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();

    *engine.device_registry.lock().unwrap() = registry(vec![video_with_ids(
        "USB Capture",
        "/dev/video2",
        "0x19f7",
        "0x0080",
    )]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            session
                .legs
                .iter()
                .any(|l| l.id == "/dev/video2" && l.is_capture),
            "the renumbered device rejoins as a live leg under its new id",
        );
        assert_eq!(
            session.active, "/dev/video2",
            "the renumbered source is re-promoted to active by stable identity",
        );
        assert!(
            !session.degraded_inputs.iter().any(|d| d == "/dev/video1"),
            "the stale old-id degraded record is cleared by the renumbered return",
        );
    }

    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
    }
}

/// Todo 36 guard (negative): when the operator explicitly switched to a DIFFERENT
/// source during the outage, the returning original device rejoins but does NOT
/// clobber the operator's new choice.
#[tokio::test]
async fn operator_switch_away_is_not_clobbered_on_return() {
    if gst::init().is_err() {
        eprintln!("SKIP operator_switch_away_not_clobbered: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("Cam 0", "usb0"),
        DiscoveredDevice::video("Cam 1", "usb1"),
    ]);
    let mut params = capture_start_params();
    params.input_id = Some("usb0".to_string());
    let session = engine
        .build_session(&params)
        .expect("a playable two-camera capture start builds");
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.state = StreamState::Streaming;
    }

    engine
        .switch_input(SwitchInputParams {
            input_id: "usb1".to_string(),
            mode: InputMode::Manual,
        })
        .await
        .expect("operator switches to the second camera");

    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("Cam 1", "usb1")]);
    engine.capture_rebind_tick();
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("Cam 0", "usb0"),
        DiscoveredDevice::video("Cam 1", "usb1"),
    ]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(
            session.active, "usb1",
            "the operator's explicit switch is respected — the returned original is not re-promoted",
        );
        assert!(
            session.legs.iter().any(|l| l.id == "usb0" && l.is_capture),
            "the returned original still rejoins as a live (non-active) leg",
        );
    }

    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
    }
}

/// A stub transport that connects cleanly, so the lifecycle `start` reaches
/// PLAYING on a fake session and its degraded-input notices are observable.
struct ConnectingTransport;
impl Transport for ConnectingTransport {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {}
}

/// The degraded set is visible at start: `start` publishes a non-fatal
/// `CaptureVideoError` notice per degraded input once the stream is up — the
/// "degraded, not dead" surface a health consumer renders.
#[tokio::test]
async fn degraded_inputs_publish_a_notice_at_start() {
    let _ = gst::init();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    let mut rx = bus.subscribe();
    engine.set_test_session_factory(Arc::new(|| {
        let mut session = Session::fake(Arc::new(ConnectingTransport));
        session.degraded_inputs = vec!["hdmi".to_string()];
        Ok(session)
    }));

    EngineControl::start(&engine, capture_start_params())
        .await
        .expect("a degraded fake session starts");

    let mut saw_notice = false;
    while let Ok(env) = rx.try_recv() {
        if let Event::Error { code, reason, .. } = &env.params {
            if *code == ProcessErrorCode::CaptureVideoError
                && reason.as_ref().is_some_and(|r| r.contains("hdmi"))
            {
                saw_notice = true;
            }
        }
    }
    assert!(
        saw_notice,
        "start publishes a degraded-input notice for hdmi"
    );
}
