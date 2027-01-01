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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::config::Config;
use cerastream_core::graph::{
    self, Framerate, LegNormalization, Overrides, Resolution, SourceKind, VideoCodec,
};
use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, InputKind, NullSink, SourceSpec};
use cerastream_core::switching::SourceState;
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::{CaptureCause, EngineError, ProcessErrorCode};
use cerastream_ipc::events::{Event, EventEnvelope};
use cerastream_ipc::messages::{
    BalancerAlgorithm, BitrateConfig as IpcBitrate, CompositionConfig, CompositionLayout,
    InputMode, SrtConfig, StartParams, StreamState, SwitchInputParams, VideoPassthrough,
};
use cerastream_ipc::EventBus;
use cerastream_testkit::skip;
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

use crate::engine::preview_leg::IdleBuildOutcome;
use cerastream_core::preview::LegControl as _;

use super::capture::{
    classify_capture_probe_outcome, realize_capture_leg, CaptureIntent, CaptureLegBuild,
    CaptureProbeOutcome, RealizedCaptureLeg,
};
use super::capture_rebind::bus_error::{
    attribute_bus_error, capture_leg_element_name, name_capture_leg_elements,
    named_capture_leg_spec, CaptureErrorRouter,
};
use super::capture_rebind::CaptureRebindCtx;
use super::composition::CompositionSession;
use super::pipeline::bus_loop;
use super::{Engine, Session, SessionMode, StreamingLevelTap, OUTPUT_CAPS};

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

#[test]
fn not_negotiated_probe_error_is_negotiation_failed() {
    gst::init().expect("GStreamer initializes for the error-message fixture");
    let message =
        gst::message::Error::builder(gst::StreamError::Format, "Internal data stream error")
            .debug("streaming stopped, reason not-negotiated (-4)")
            .build();
    let gst::MessageView::Error(error) = message.view() else {
        panic!("the fixture must be an error message");
    };

    assert_eq!(
        classify_capture_probe_outcome(CaptureProbeOutcome::Pipeline {
            reached_playing: false,
            sample_received: false,
            error: Some(error),
        }),
        super::capture_resilience::LegReadiness::Unavailable(CaptureCause::NegotiationFailed,),
    );
}

#[test]
fn playing_without_a_sample_is_no_signal() {
    assert_eq!(
        classify_capture_probe_outcome(CaptureProbeOutcome::Pipeline {
            reached_playing: true,
            sample_received: false,
            error: None,
        }),
        super::capture_resilience::LegReadiness::Unavailable(CaptureCause::NoSignal),
    );
}

#[test]
fn ebusy_resource_probe_error_is_device_busy() {
    gst::init().expect("GStreamer initializes for the error-message fixture");
    let message =
        gst::message::Error::builder(gst::ResourceError::Busy, "Device or resource busy").build();
    let gst::MessageView::Error(error) = message.view() else {
        panic!("the fixture must be an error message");
    };

    assert_eq!(
        classify_capture_probe_outcome(CaptureProbeOutcome::Pipeline {
            reached_playing: false,
            sample_received: false,
            error: Some(error),
        }),
        super::capture_resilience::LegReadiness::Unavailable(CaptureCause::DeviceBusy),
    );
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
        skip!("capture-resilience characterization: gstreamer init failed");
        return;
    }
    let Some((healthy, switch)) = switch_pipeline() else {
        skip!("capture-resilience characterization: fallbackswitch unavailable");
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
    let (mixed, switch) = switch_pipeline().expect("fallbackswitch was available above");
    playable_leg(&mixed, &switch, 0);
    if !signal_less_leg(&mixed, &switch, 1) {
        let _ = mixed.set_state(gst::State::Null);
        skip!("capture-resilience characterization: v4l2src unavailable");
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
///
/// Its elements carry the SAME leg-scoped names `realize_capture_leg` applies in
/// production, so a bus error posted against one of them is attributed by the real
/// `capture_bus_error` path rather than a test-only shortcut.
pub(super) fn realize_fake_playable(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    leg_id: &str,
    index: usize,
) -> Result<RealizedCaptureLeg, EngineError> {
    use graph::{ElementSpec, GraphSpec};

    let mut spec = GraphSpec::new();
    for element in [
        ElementSpec::new("videotestsrc").prop("is-live", "true"),
        ElementSpec::new("videoconvert"),
        ElementSpec::new("videoscale"),
        ElementSpec::new("videorate"),
        ElementSpec::caps(OUTPUT_CAPS),
        ElementSpec::new("queue"),
    ] {
        let index = spec.push(element);
        if index > 0 {
            spec.link(index - 1, index);
        }
    }
    name_capture_leg_elements(&mut spec, leg_id);
    realize_capture_leg(pipeline, switch, &spec, index)
}

/// A leg-realizer keyed by device id: ids in `signal_less` return `Ok(None)`
/// (degrade), every other id realizes a playable stand-in leg.
fn realizer_marking(signal_less: &'static [&'static str]) -> Arc<super::LegRealizer> {
    Arc::new(move |pipeline, switch, id, index| {
        if signal_less.contains(&id) {
            Ok(None)
        } else {
            realize_fake_playable(pipeline, switch, id, index).map(Some)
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
        source_orientation: None,
        orientation_owner: None,
        format_owner: None,
        locked_size: None,
        picture_shape: None,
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
        input_mode: None,
        composition: None,
        failover_rate_policy: None,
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
        skip!("signal_less_start_survives: gstreamer init failed");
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
        session.cameras.is_lost("hdmi"),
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

/// F1: a two-leg start that selected the SECOND device (`start.input_id` =
/// "zeta") must actually stream the second device, not the first.
///
/// `fallbackswitch` resets its active sink pad to its FIRST sink pad on the
/// Ready→Paused transition, silently discarding the `active-pad` the graph was
/// assembled with. The engine re-asserts the resolved start leg once the pipeline
/// is PLAYING (`Session::reassert_active_pad`); this pins both that the element
/// reset happens and that the re-assert wins, on a real two-leg session.
#[test]
fn a_start_on_the_second_leg_streams_the_second_leg() {
    if gst::init().is_err() {
        skip!("a_start_on_the_second_leg_streams_the_second_leg: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("Alpha", "alpha"),
        DiscoveredDevice::video("Zeta", "zeta"),
    ]);
    let params = StartParams {
        input_id: Some("zeta".to_string()),
        ..capture_start_params()
    };

    let mut session = engine
        .build_session(&params)
        .expect("a two-leg start builds");
    assert_eq!(
        session.active, "zeta",
        "the requested device is the resolved start leg",
    );

    // The transition the engine drives; Ready→Paused fires the element's reset.
    let _ = session.pipeline.set_state(gst::State::Paused);
    let _ = session.pipeline.state(gst::ClockTime::from_seconds(5));
    let switch = session
        .switch
        .as_ref()
        .expect("the transcode session has a switch");
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad"),
        session.leg_pad("alpha").cloned(),
        "the element resets its active pad to the first sink pad on Ready→Paused",
    );

    // The production re-assert restores the requested leg.
    session
        .reassert_active_pad()
        .expect("a writable fallbackswitch accepts the re-assert");
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad"),
        session.leg_pad("zeta").cloned(),
        "the re-assert makes the requested leg the element's active pad",
    );

    let _ = session.pipeline.set_state(gst::State::Null);
    session.teardown();
}

/// Todo 16: the operator EXPLICITLY selected a source and it is signal-less at
/// start. The stream must not silently continue on a DIFFERENT camera — that is
/// the "it tries to fall back to HDMI" report: from the operator's seat the
/// engine quietly streamed something they did not pick. The unplayed graph
/// reserves a placeholder pad, but activation must fail before it goes on air.
#[test]
fn selected_source_signal_less_at_start_never_repoints_to_another_camera() {
    if gst::init().is_err() {
        skip!("selected_source_signal_less_never_repoints: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&["hdmi"]));
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("USB Capture", "usb"),
        DiscoveredDevice::video("HDMI", "hdmi"),
    ]);
    let mut params = capture_start_params();
    params.input_id = Some("hdmi".to_string());

    let mut session = engine
        .build_session(&params)
        .expect("the provisional graph builds before the activation check");

    assert_ne!(
        session.active, "usb",
        "the selected source degrading must NOT silently repoint the stream onto \
         another camera the operator never chose",
    );
    assert_eq!(
        session.active, "a",
        "the provisional graph holds the placeholder pad",
    );
    assert!(
        session.cameras.is_lost("hdmi"),
        "the selected signal-less input is recorded for the final check",
    );
    assert!(
        session.legs.iter().any(|l| l.id == "usb" && l.is_capture),
        "another camera really is available",
    );
    let refusal = session.refuse_moved_cameras(
        super::capture_resilience::StartOrigin::Operator,
        params.input_id.as_deref(),
    );
    let Err(EngineError::CaptureUnavailable { capture_causes, .. }) = refusal else {
        panic!("the unplayed placeholder must not pass activation");
    };
    assert_eq!(capture_causes.len(), 1);
    assert_eq!(capture_causes[0].device, "hdmi");
    assert_eq!(capture_causes[0].cause, CaptureCause::NoSignal);
    let _ = session.pipeline.set_state(gst::State::Null);
    session.teardown();
}

/// Todo 16 guard (the branch that MUST NOT change): with NO operator selection
/// the start is in auto mode, which never promised a specific camera — so a
/// signal-less first device still fails over to the playable one.
#[test]
fn auto_mode_start_still_fails_over_to_the_playable_camera() {
    if gst::init().is_err() {
        skip!("auto_mode_start_still_fails_over: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&["hdmi"]));
    *engine.device_registry.lock().unwrap() = registry(vec![
        DiscoveredDevice::video("HDMI", "hdmi"),
        DiscoveredDevice::video("USB Capture", "usb"),
    ]);
    let mut params = capture_start_params();
    params.input_id = None;

    let mut session = engine
        .build_session(&params)
        .expect("an auto-mode start builds on the playable camera");

    assert_eq!(
        session.active, "usb",
        "auto mode still fails over to the playable camera — only an EXPLICIT \
         selection is protected from the silent repoint",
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
        skip!("only_source_missing: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&["hdmi"]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("HDMI", "hdmi")]);

    let result = engine
        .build_session(&capture_start_params())
        .map_err(|error| match error {
            EngineError::CaptureUnavailable { message, .. } => EngineError::ParamsInvalid(message),
            other => other,
        });
    match result {
        Err(EngineError::ParamsInvalid(msg)) => assert!(
            msg.contains("capture-source-unavailable"),
            "typed capture-source-unavailable, got: {msg}",
        ),
        Err(other) => panic!("expected a typed ParamsInvalid, got {other:?}"),
        Ok(_) => panic!("only-source-missing must NOT build a session"),
    }
}

#[test]
fn only_source_missing_carries_no_signal_in_structured_error_data() {
    if gst::init().is_err() {
        skip!("only_source_missing_structured: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&["hdmi"]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("HDMI", "hdmi")]);

    match engine.build_session(&capture_start_params()) {
        Err(EngineError::CaptureUnavailable { capture_causes, .. }) => assert_eq!(
            capture_causes,
            vec![cerastream_ipc::error::CaptureCauseEntry {
                device: "hdmi".to_string(),
                cause: CaptureCause::NoSignal,
            }],
        ),
        Err(other) => panic!("expected structured capture error, got {other:?}"),
        Ok(_) => panic!("only-source-missing must NOT build a session"),
    }
}

#[test]
fn unselected_probe_error_rejoins_without_a_hotplug() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    *engine.device_registry_guard() = registry(vec![
        DiscoveredDevice::video("Program", "program"),
        DiscoveredDevice::video("Backup", "backup"),
    ]);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        if id == "backup" {
            return Err(EngineError::Internal("probe failed".into()));
        }
        realize_fake_playable(pipeline, switch, id, index).map(Some)
    }));
    let mut params = capture_start_params();
    params.input_id = Some("program".into());
    let session = engine.build_session(&params).unwrap();
    let waiting = session.cameras.lost();
    let cause = session
        .rebind
        .as_ref()
        .unwrap()
        .capture_causes
        .get("backup")
        .copied();
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.state = StreamState::Streaming;
    }
    engine.set_test_leg_realizer(realizer_marking(&[]));
    engine.capture_rebind_tick();
    let mut session = engine.inner.lock().session.take().unwrap();
    let rejoined = session.switch_target_pad("backup").is_some();
    let active = session.active.clone();
    let remaining = session.cameras.lost();
    session.teardown();
    assert_eq!(waiting, ["backup"]);
    assert_eq!(cause, Some(CaptureCause::NegotiationFailed));
    assert!(rejoined);
    assert_eq!(active, "program");
    assert!(remaining.is_empty());
}

#[test]
fn selected_capture_build_error_is_fatal_with_a_playable_fallback() {
    if gst::init().is_err() {
        skip!("selected_capture_build_error: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        if id == "selected" {
            Err(EngineError::Internal(
                "selected device is incompatible".to_string(),
            ))
        } else {
            realize_fake_playable(pipeline, switch, id, index).map(Some)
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
        skip!("missing_selected_device: gstreamer init failed");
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
        skip!("mid_stream_vanish_then_return: gstreamer init failed");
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

    // The USB device vanishes — it was the ONLY real capture leg, so the
    // program falls over to standby (Todo 7) instead of the pre-standby
    // fallback: its leg is torn down and recorded degraded exactly as before,
    // but the post-vanish active leg is now "standby", not "a".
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
            session.cameras.is_lost("usb"),
            "the vanished device is recorded degraded",
        );
        assert_eq!(
            session.active, "standby",
            "the last real camera vanishing falls over to standby, not synthetic 'a'",
        );
    }
    let vanish_notices = drain_error_reasons(&mut rx);
    assert!(
        vanish_notices
            .iter()
            .any(|r| r.contains("all capture inputs unavailable")),
        "the standby-entry notice fires, got: {vanish_notices:?}",
    );

    // The USB device returns and probes playable: the leg rejoins and standby
    // exits IMMEDIATELY (no dwell — the one re-promotion case that isn't
    // deferred).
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
            !session.cameras.is_lost("usb"),
            "the rejoined device is no longer degraded",
        );
        assert_eq!(
            session.active, "usb",
            "standby exits immediately once the real camera rejoins",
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
        skip!("same_id_rejoin_repromotes: gstreamer init failed");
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

#[tokio::test]
async fn same_id_recovery_restores_active_roster_status_and_admission() {
    assert_same_id_recovery("usb", SourceState::Active).await;
}

#[tokio::test]
async fn same_id_recovery_restores_standby_roster_status_and_admission() {
    assert_same_id_recovery("peer", SourceState::Standby).await;
}

async fn assert_same_id_recovery(initial_active: &str, recovered_state: SourceState) {
    // Given two built capture legs, with USB either active or on standby.
    gst::init().expect("GStreamer");
    let devices = vec![
        DiscoveredDevice::video("USB Capture", "usb"),
        DiscoveredDevice::video("Other Capture", "peer"),
    ];
    let (engine, _) = streaming_engine(devices.clone());
    let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
    let read = Arc::clone(&clock);
    engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .rebind
        .as_mut()
        .unwrap()
        .test_clock = Some(Arc::new(move || *read.lock().unwrap()));
    engine
        .switch_input(SwitchInputParams {
            input_id: initial_active.into(),
            mode: InputMode::Manual,
        })
        .await
        .expect("initial operator selection");
    let before = engine.list_switch_targets().await.unwrap();

    *engine.device_registry.lock().unwrap() = registry(vec![devices[1].clone()]);
    engine.capture_rebind_tick();
    let lost = engine.list_switch_targets().await.unwrap();
    assert!(!lost.switch_targets.iter().any(|t| t.input_id == "usb"));
    assert!(matches!(
        engine.switch_input(SwitchInputParams {
            input_id: "usb".into(), mode: InputMode::Manual,
        }).await,
        Err(EngineError::DeviceNotFound(id)) if id == "usb"
    ));

    // When the same device ID returns through the production rebind tick.
    *engine.device_registry.lock().unwrap() = registry(devices);
    engine.capture_rebind_tick();
    if initial_active == "usb" {
        *clock.lock().unwrap() += Duration::from_millis(3000);
        engine.capture_rebind_tick();
    }
    let recovered = engine.list_switch_targets().await.unwrap();
    let (status, state) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(session.leg_pad("usb").unwrap().is_linked());
        assert!(!session.cameras.is_lost("usb"));
        assert_eq!(
            session
                .switch
                .as_ref()
                .unwrap()
                .property::<Option<gst::Pad>>("active-pad"),
            session.leg_pad(initial_active).cloned(),
        );
        (
            serde_json::to_value(session.active_encode()).unwrap(),
            session.switch_engine.state("usb"),
        )
    };
    let admission = engine
        .switch_input(SwitchInputParams {
            input_id: "usb".into(),
            mode: InputMode::Manual,
        })
        .await;
    let (selected, selected_state, selected_pad) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (
            session.active.clone(),
            session.switch_engine.state("usb"),
            session
                .switch
                .as_ref()
                .unwrap()
                .property::<Option<gst::Pad>>("active-pad")
                == session.leg_pad("usb").cloned(),
        )
    };
    engine.shutdown().await;

    // Then query, serialized status, FSM and actual admission agree on the rebuilt leg.
    let expected = serde_json::json!([
        {"input_id": "peer", "kind": "capture"},
        {"input_id": "a", "kind": "synthetic"},
        {"input_id": "b", "kind": "synthetic"},
        {"input_id": "usb", "kind": "capture"},
    ]);
    assert_eq!(
        serde_json::to_value(&recovered.switch_targets).unwrap(),
        expected,
        "recovered FSM={state:?}, admission={admission:?}"
    );
    assert_eq!(recovered.session_id, before.session_id);
    assert_eq!(recovered.active_input.as_deref(), Some(initial_active));
    assert_eq!(status["active_input"], initial_active);
    assert_eq!(status["switch_targets"], expected);
    assert_eq!(state, Some(recovered_state));
    assert_eq!(
        admission
            .expect("recovered target is admitted")
            .active_input,
        "usb"
    );
    assert_eq!(selected, "usb");
    assert_eq!(selected_state, Some(SourceState::Active));
    assert!(selected_pad, "switch-input selects the recovered pad");
}

#[tokio::test]
async fn automatic_selection_does_not_move_the_pad_when_fsm_refuses() {
    // Given a built first leg whose FSM is still probing, and another active leg.
    gst::init().expect("GStreamer");
    let (engine, _) = streaming_engine(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    engine
        .switch_input(SwitchInputParams {
            input_id: "b".into(),
            mode: InputMode::Manual,
        })
        .await
        .unwrap();
    let (active, fsm_active, pad) = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.switch_engine.source_lost("usb").unwrap();
        session.switch_engine.source_reattached("usb").unwrap();

        // When automatic failover tries that ineligible first leg.
        session.repoint_active_to_first_leg();
        (
            session.active.clone(),
            session.switch_engine.active().map(str::to_owned),
            session
                .switch
                .as_ref()
                .unwrap()
                .property::<Option<gst::Pad>>("active-pad")
                == session.leg_pad("b").cloned(),
        )
    };
    engine.shutdown().await;
    // Then neither the physical pad nor the reported selection bypasses the FSM.
    assert_eq!(active, "b");
    assert_eq!(fsm_active.as_deref(), Some("b"));
    assert!(pad);
}

#[test]
fn rejected_recovery_transition_keeps_the_leg_degraded_without_success_notices() {
    // Given a returning capture whose FSM changed while its probe was unlocked.
    gst::init().expect("GStreamer");
    let device = DiscoveredDevice::video("USB Capture", "usb");
    let (engine, mut rx) = streaming_engine(vec![device.clone()]);
    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();
    drain_error_reasons(&mut rx);
    let inner = Arc::clone(&engine.inner);
    engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
        let leg = realize_fake_playable(pipeline, switch, id, index)?;
        inner
            .lock()
            .session
            .as_mut()
            .unwrap()
            .switch_engine
            .source_reattached(id)
            .unwrap();
        Ok(Some(leg))
    }));

    // When commit cannot perform the expected Lost -> Probing transition.
    *engine.device_registry.lock().unwrap() = registry(vec![device]);
    engine.capture_rebind_tick();
    let (degraded, built, attempts) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (
            session.cameras.lost(),
            session.leg_pad("usb").is_some(),
            session
                .rebind
                .as_ref()
                .unwrap()
                .lanes
                .get("usb")
                .map(|lane| lane.fast_attempts),
        )
    };
    let notices = drain_error_reasons(&mut rx);
    teardown_live_session(&engine);

    // Then the attempted leg is discarded, not reported as recovered or promoted.
    assert_eq!(degraded, ["usb"]);
    assert!(!built);
    assert_eq!(attempts, Some(1));
    assert!(notices.is_empty(), "no recovery success: {notices:?}");
}

/// Todo 36: a renumbered replug — the operator's source returns under a NEW engine
/// id (`/dev/video1`→`/dev/video2`) but the SAME reboot-stable identity — rejoins
/// AND is re-promoted to active, matched by stable identity not node path.
#[test]
fn renumbered_rejoin_repromotes_to_active() {
    if gst::init().is_err() {
        skip!("renumbered_rejoin_repromotes: gstreamer init failed");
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
            !session.cameras.is_lost("/dev/video1"),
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
        skip!("operator_switch_away_not_clobbered: gstreamer init failed");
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
        session.cameras.set_lost(&["hdmi".to_string()]);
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

/// Todo 16 event surface (the control-socket evidence this policy is proven by):
/// a degraded input that is the operator's OWN selection publishes a notice
/// DISTINCT from the plain degraded one, stating the stream will not move itself.
/// A consumer must be able to tell the two apart to render an honest state.
#[tokio::test]
async fn a_degraded_selection_publishes_a_distinct_notice_at_start() {
    let _ = gst::init();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    let mut rx = bus.subscribe();
    engine.set_test_session_factory(Arc::new(|| {
        let mut session = Session::fake(Arc::new(ConnectingTransport));
        session
            .cameras
            .set_lost(&["hdmi".to_string(), "usb1".to_string()]);
        session.rebind = Some(CaptureRebindCtx::fake_degraded_selected("hdmi"));
        Ok(session)
    }));

    EngineControl::start(&engine, capture_start_params())
        .await
        .expect("a degraded-selection fake session starts");

    let reasons = drain_error_reasons(&mut rx);
    let selected = reasons
        .iter()
        .find(|r| r.contains("hdmi"))
        .expect("the degraded SELECTION publishes a notice");
    assert!(
        selected.contains("selected capture input"),
        "the selected input's notice names it as the SELECTION, got: {selected}",
    );
    assert!(
        selected.contains("will NOT switch"),
        "the notice states the stream does not move itself, got: {selected}",
    );
    let other = reasons
        .iter()
        .find(|r| r.contains("usb1"))
        .expect("a non-selected degraded input still publishes its plain notice");
    assert!(
        !other.contains("selected capture input"),
        "a degraded NON-selection keeps the plain notice, got: {other}",
    );
}

/// Todo 20's wire half of the same policy: the distinction above must survive as a
/// FIELD, because a consumer that has to string-match prose has no contract at all.
#[tokio::test]
async fn a_degraded_selection_is_flagged_on_the_wire_not_only_in_its_prose() {
    let _ = gst::init();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    let mut rx = bus.subscribe();
    engine.set_test_session_factory(Arc::new(|| {
        let mut session = Session::fake(Arc::new(ConnectingTransport));
        session
            .cameras
            .set_lost(&["hdmi".to_string(), "usb1".to_string()]);
        session.rebind = Some(CaptureRebindCtx::fake_degraded_selected("hdmi"));
        Ok(session)
    }));

    EngineControl::start(&engine, capture_start_params())
        .await
        .expect("a degraded-selection fake session starts");

    let mut flagged = Vec::new();
    while let Ok(env) = rx.try_recv() {
        if let Event::Error {
            reason: Some(reason),
            selected,
            ..
        } = &env.params
        {
            flagged.push((reason.clone(), *selected));
        }
    }

    let (_, hdmi_selected) = flagged
        .iter()
        .find(|(reason, _)| reason.contains("hdmi"))
        .expect("the degraded SELECTION publishes a notice");
    assert!(
        *hdmi_selected,
        "the operator's own degraded selection is flagged selected on the wire",
    );

    let (_, usb_selected) = flagged
        .iter()
        .find(|(reason, _)| reason.contains("usb1"))
        .expect("a non-selected degraded input still publishes its plain notice");
    assert!(
        !*usb_selected,
        "a degraded NON-selection must not claim to be the operator's selection",
    );
}

/// The PRODUCTION realize path stamps attributable names. The leg-realizer the
/// behavior tests use stands in for a device, so this drives the real
/// `name_capture_leg_elements` → `realize_capture_leg` chain instead: a change that
/// stops stamping the spec, or stops honoring `ElementSpec::name`, silently breaks
/// every degrade below and is caught here.
#[test]
fn the_production_realize_path_names_elements_for_attribution() {
    if gst::init().is_err() {
        skip!("production_realize_path_names_elements: gstreamer init failed");
        return;
    }
    let Some((pipeline, switch)) = switch_pipeline() else {
        skip!("production_realize_path_names_elements: fallbackswitch unavailable");
        return;
    };
    let source = SourceSpec::build(InputKind::TestPattern {
        resolution: Resolution::P1080,
        framerate: Framerate::F30,
    });
    let mut spec =
        graph::build_capture_leg(&source, None, &LegNormalization::software(OUTPUT_CAPS));
    name_capture_leg_elements(&mut spec, "/dev/video0");

    let realized = realize_capture_leg(&pipeline, &switch, &spec, 0)
        .expect("the capture leg realizes into the switch");
    let head = realized.elements.first().expect("the leg owns elements");
    assert_eq!(
        attribute_bus_error(Some(head.upcast_ref())),
        Some("/dev/video0".to_string()),
        "an error against the element itself is attributed to its leg",
    );
    let pad = head
        .static_pad("src")
        .expect("the head element has a src pad");
    assert_eq!(
        attribute_bus_error(Some(pad.upcast_ref())),
        Some("/dev/video0".to_string()),
        "and so is one against a PAD, by walking the ownership chain up",
    );
    let _ = pipeline.set_state(gst::State::Null);
}

/// The seam every probed leg resolves its spec through stamps the names, so no
/// production path can splice a leg the bus watch cannot attribute.
#[test]
fn the_probed_leg_spec_seam_always_stamps_the_names() {
    if gst::init().is_err() {
        skip!("probed_leg_spec_seam_stamps_names: gstreamer init failed");
        return;
    }
    let overrides = Overrides::default();
    let build = CaptureLegBuild {
        out_caps: OUTPUT_CAPS,
        intent: CaptureIntent::Explicit(SourceKind::Hdmi),
        selected: Some("/dev/video0"),
        overrides: &overrides,
        plan: super::platform_plan::PlatformPlan::new(HardwareKind::Generic),
        video: VideoCodec::X264,
        input_mode: None,
    };
    let device = DiscoveredDevice::video("HDMI", "/dev/video0");

    let spec = named_capture_leg_spec(&build, &device).expect("the HDMI leg spec resolves");

    assert!(!spec.elements.is_empty(), "the leg has elements to name");
    for (index, element) in spec.elements.iter().enumerate() {
        assert_eq!(
            element.name.as_deref(),
            Some(capture_leg_element_name("/dev/video0", index).as_str()),
            "element {index} carries its leg-scoped name",
        );
    }
}

// === post-splice bus errors (the mid-stream half of Todo 35) ===
//
// The pre-flight probe only guards the START decision. These drive a REAL
// GStreamer `Error` message through the REAL `bus_loop` + `CaptureErrorRouter`,
// which is the path a leg takes when it passes pre-flight and then crashes.

/// Build a capture session over `devices` (all playable, so each leg passes
/// pre-flight and IS spliced) and commit it as the live streaming session.
pub(super) fn streaming_engine(
    devices: Vec<DiscoveredDevice>,
) -> (Engine, tokio::sync::broadcast::Receiver<Arc<EventEnvelope>>) {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    let rx = bus.subscribe();
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() = registry(devices);

    let session = engine
        .build_session(&capture_start_params())
        .expect("a playable capture start builds");
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.state = StreamState::Streaming;
    }
    (engine, rx)
}

/// The head element of a live capture leg — the object a real v4l2 failure names
/// as its bus message's `src`.
fn leg_head_element(engine: &Engine, id: &str) -> gst::Element {
    engine
        .inner
        .lock()
        .session
        .as_ref()
        .expect("a live session")
        .legs
        .iter()
        .find(|l| l.id == id)
        .unwrap_or_else(|| panic!("capture leg '{id}' is live"))
        .elements
        .first()
        .expect("a capture leg owns its elements")
        .clone()
}

/// Post one real `Error` message against `src` and run it through the real
/// `bus_loop`, returning every error reason published.
///
/// A trailing EOS is the synchronization barrier: `bus_loop` drains the bus in
/// order, so observing the terminal status EOS publishes proves the error ahead of
/// it was already routed — no sleep, nothing timing-dependent.
fn route_bus_error(
    engine: &Engine,
    rx: &mut tokio::sync::broadcast::Receiver<Arc<EventEnvelope>>,
    src: &gst::Element,
    message: &str,
) -> Vec<String> {
    let gst_bus = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .bus()
        .unwrap();
    gst_bus
        .post(
            gst::message::Error::builder(gst::ResourceError::Failed, message)
                .src(src)
                .build(),
        )
        .expect("post the capture error onto the test bus");
    gst_bus
        .post(gst::message::Eos::new())
        .expect("post the EOS barrier onto the test bus");

    let stop = Arc::new(AtomicBool::new(false));
    let handle = {
        let event_bus = engine.bus.get().cloned();
        let router = CaptureErrorRouter::live(Arc::clone(&engine.inner));
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            bus_loop(
                gst_bus,
                event_bus,
                StreamingLevelTap::default(),
                router,
                stop,
            );
        })
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut reasons = Vec::new();
    let mut reached_barrier = false;
    while !reached_barrier && Instant::now() < deadline {
        match rx.try_recv() {
            Ok(env) => match &env.params {
                Event::Error {
                    reason: Some(reason),
                    ..
                } => reasons.push(reason.clone()),
                Event::Status {
                    streaming: false, ..
                } => reached_barrier = true,
                _ => {}
            },
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    stop.store(true, Ordering::Release);
    handle.join().expect("the bus loop thread joins");
    assert!(
        reached_barrier,
        "the bus loop never drained the EOS barrier"
    );
    reasons
}

pub(super) fn teardown_live_session(engine: &Engine) {
    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
    }
}

/// A capture leg that fails AFTER passing pre-flight, while another capture leg is
/// still live, degrades gracefully: it leaves the live pipeline, it is RECORDED
/// degraded so the existing rejoin machinery owns its recovery, the operator gets
/// the calm notice, and the raw GStreamer string never reaches the event stream.
#[test]
fn a_post_splice_capture_error_degrades_while_another_leg_is_live() {
    if gst::init().is_err() {
        skip!("a_post_splice_capture_error_degrades: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("USB Capture", "usb"),
        DiscoveredDevice::video("HDMI", "hdmi"),
    ]);
    let head = leg_head_element(&engine, "hdmi");

    // The exact shape journalctl recorded on the board when /dev/video0 crashed
    // moments after being spliced.
    let raw = "Failed to allocate a buffer";
    let reasons = route_bus_error(&engine, &mut rx, &head, raw);

    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            !session.legs.iter().any(|l| l.id == "hdmi"),
            "the crashed leg is removed from the live pipeline",
        );
        assert!(
            session.cameras.is_lost("hdmi"),
            "and RECORDED degraded, so capture_rebind_tick can recover it",
        );
        assert!(
            session.legs.iter().any(|l| l.id == "usb" && l.is_capture),
            "the surviving capture leg keeps the stream up",
        );
    }
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("hdmi") && r.contains("streaming continues")),
        "the operator gets the calm degraded notice, got: {reasons:?}",
    );
    assert!(
        !reasons.iter().any(|r| r == raw),
        "the raw GStreamer error must NOT reach the operator, got: {reasons:?}",
    );

    teardown_live_session(&engine);
}

/// Superseded by Todo 7's standby policy (was
/// `the_only_capture_leg_erroring_still_surfaces_the_engine_error`, which pinned
/// the pre-standby behaviour): the SAME failure with no other capture leg no
/// longer surfaces a raw, undirected engine error. It enters standby — the
/// leg is torn down and degraded exactly like any other lost leg, so the
/// EXISTING rejoin machinery can bring it back — and the program keeps
/// streaming instead of leaving the operator with a dead-end error and no
/// indication the stream is still alive.
#[test]
fn the_only_capture_leg_erroring_enters_standby_and_stays_rejoinable() {
    if gst::init().is_err() {
        skip!("only_capture_leg_erroring_enters_standby: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![DiscoveredDevice::video("HDMI", "hdmi")]);
    let head = leg_head_element(&engine, "hdmi");

    let raw = "Internal data stream error";
    let reasons = route_bus_error(&engine, &mut rx, &head, raw);

    assert!(
        !reasons.iter().any(|r| r == raw),
        "the raw GStreamer string must NOT reach the operator, got: {reasons:?}",
    );
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("all capture inputs unavailable")),
        "the standby-entry notice fires, got: {reasons:?}",
    );
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert!(
        !session.legs.iter().any(|l| l.id == "hdmi"),
        "the last real capture leg is torn down, same as any other lost leg",
    );
    assert!(
        session.cameras.is_lost("hdmi"),
        "and stays REJOINABLE — recorded degraded for the existing rejoin loop",
    );
    assert_eq!(
        session.active, "standby",
        "the program falls over to the passive standby leg, not left dead",
    );
    drop(inner);

    teardown_live_session(&engine);
}

/// The unification proof: a leg degraded through the BUS-ERROR path is picked up
/// and re-spliced by `capture_rebind_tick`'s EXISTING rejoin logic. The registry is
/// UNCHANGED throughout — a fixed SoC HDMI-RX never leaves it, which is exactly why
/// the pre-fix code could not recover: the leg was absent from the lost cameras,
/// so `plan_rejoins` never considered it and every switch answered "device not
/// found" until an unrelated hotplug event happened by.
#[test]
fn a_bus_error_degraded_leg_rejoins_through_the_existing_rebind_tick() {
    if gst::init().is_err() {
        skip!("bus_error_degraded_leg_rejoins: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("USB Capture", "usb"),
        DiscoveredDevice::video("HDMI", "hdmi"),
    ]);
    let head = leg_head_element(&engine, "hdmi");
    route_bus_error(&engine, &mut rx, &head, "Failed to allocate a buffer");
    assert!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .cameras
            .is_lost("hdmi"),
        "the bus-error degrade recorded the leg",
    );

    engine.capture_rebind_tick();

    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            session.legs.iter().any(|l| l.id == "hdmi" && l.is_capture),
            "the recovered leg is re-spliced by the existing rejoin machinery",
        );
        assert!(
            !session.cameras.is_lost("hdmi"),
            "and is no longer recorded degraded",
        );
    }
    let rejoin_notices = drain_error_reasons(&mut rx);
    assert!(
        rejoin_notices
            .iter()
            .any(|r| r.contains("hdmi") && r.contains("rejoined")),
        "the rejoin publishes the SAME notice a hotplug return does, got: {rejoin_notices:?}",
    );

    teardown_live_session(&engine);
}

// === libuvc-held devices: the engine must not read its OWN open as an unplug ===

/// A video device advertising a compressed UVC codec, so the capture family
/// resolves to `InputKind::UvcH264`/`UvcH265` — i.e. a leg driven through libuvc,
/// which detaches the kernel driver and takes the v4l2 node with it.
pub(super) fn uvc_video(display_name: &str, path: &str, media_type: &str) -> DiscoveredDevice {
    let mut d = DiscoveredDevice::video(display_name, path);
    d.caps_summary.media_types = vec![media_type.to_string()];
    d
}

fn start_streaming_session(engine: &Engine, params: &StartParams) {
    let session = engine
        .build_session(params)
        .expect("a playable capture start builds");
    let mut inner = engine.inner.lock();
    inner.session = Some(session);
    inner.state = StreamState::Streaming;
}

fn teardown_session(engine: &Engine) {
    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
    }
}

/// The defect: `libuvch264src` drives the camera through libuvc, which detaches
/// `uvcvideo` for the whole session, so the device's `/dev/videoN` disappears the
/// moment the leg opens it. The v4l2 device monitor reported that as a removal
/// and the rebind tick tore the leg down as "device vanished mid-stream" seconds
/// after `start` — the engine reading its OWN open as an unplug, which failed the
/// operator's chosen camera over to another input.
#[test]
fn a_device_this_engine_holds_through_libuvc_is_not_torn_down_when_its_node_vanishes() {
    if gst::init().is_err() {
        skip!("libuvc_held_not_torn_down: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    let mut rx = bus.subscribe();
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![uvc_video("DJIPocket3", "uvc", "video/x-h264")]);

    start_streaming_session(&engine, &capture_start_params());
    assert!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .legs
            .iter()
            .any(|l| l.id == "uvc" && l.held_device.is_some()),
        "the libuvc-driven leg records the device it holds",
    );

    // libuvc detaches uvcvideo: the node -- and so the registry entry -- is gone
    // for as long as the leg holds the camera.
    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();

    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            session.legs.iter().any(|l| l.id == "uvc" && l.is_capture),
            "the held leg survives its own node's disappearance",
        );
        assert!(
            !session.cameras.is_lost("uvc"),
            "a self-inflicted node absence is not a degrade",
        );
    }
    let notices = drain_error_reasons(&mut rx);
    assert!(
        !notices.iter().any(|r| r.contains("vanished")),
        "no vanish notice is published for a device we hold, got: {notices:?}",
    );

    teardown_session(&engine);
}

/// The other half of the same bug: `list-devices` dropped the held camera, so
/// CeraUI badged it `Lost` / "Device disconnected" while the engine was streaming
/// from it.
#[tokio::test]
async fn a_device_this_engine_holds_through_libuvc_stays_in_list_devices() {
    if gst::init().is_err() {
        skip!("libuvc_held_stays_listed: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![uvc_video("DJIPocket3", "uvc", "video/x-h264")]);
    start_streaming_session(&engine, &capture_start_params());

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    let listed = engine.list_devices(None).await.expect("list-devices");
    assert!(
        listed.devices.iter().any(|d| d.input_id == "uvc"),
        "a held camera stays listed while we hold it, got: {:?}",
        listed
            .devices
            .iter()
            .map(|d| &d.input_id)
            .collect::<Vec<_>>(),
    );

    teardown_session(&engine);
    let after = engine.list_devices(None).await.expect("list-devices");
    assert!(
        !after.devices.iter().any(|d| d.input_id == "uvc"),
        "once no leg holds it, an absent device is absent again",
    );
}

/// NEGATIVE CONTROL — the suppression must be scoped to the leg that holds the
/// device, never to a device kind. An MJPEG leg opens `/dev/videoN` directly, so
/// its node vanishing IS a real unplug and must still degrade.
#[test]
fn a_v4l2_driven_leg_still_degrades_when_its_node_vanishes() {
    if gst::init().is_err() {
        skip!("v4l2_leg_still_degrades: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() =
        registry(vec![uvc_video("USB Capture", "mjpeg", "image/jpeg")]);
    start_streaming_session(&engine, &capture_start_params());
    assert!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .legs
            .iter()
            .any(|l| l.id == "mjpeg" && l.held_device.is_none()),
        "a v4l2-driven leg holds nothing",
    );

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert!(
        !session.legs.iter().any(|l| l.id == "mjpeg"),
        "a real unplug still tears the leg down",
    );
    assert!(
        session.cameras.is_lost("mjpeg"),
        "a real unplug is still recorded degraded",
    );
    drop(inner);
    teardown_session(&engine);
}

/// The suppression is bound to the LEG, not to the device: once the leg is gone
/// (here, torn down by the bus-error degrade a genuine mid-stream USB disconnect
/// produces), the same camera stops being vouched for and reports lost normally.
#[tokio::test]
async fn a_held_device_stops_being_vouched_for_once_its_leg_is_degraded() {
    if gst::init().is_err() {
        skip!("held_stops_after_degrade: gstreamer init failed");
        return;
    }
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() = registry(vec![
        uvc_video("DJIPocket3", "uvc", "video/x-h264"),
        DiscoveredDevice::video("HDMI", "hdmi"),
    ]);
    start_streaming_session(&engine, &capture_start_params());

    // A genuine disconnect: the element fails, the leg is degraded through the
    // single writer the bus-error path shares with the hotplug reconcile.
    engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .degrade_capture_leg("uvc");

    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("HDMI", "hdmi")]);
    let listed = engine.list_devices(None).await.expect("list-devices");
    assert!(
        !listed.devices.iter().any(|d| d.input_id == "uvc"),
        "a degraded leg no longer vouches for its device",
    );

    teardown_session(&engine);
}

/// The IDLE preview opens a capture device too, and for a libuvc family it
/// detaches `uvcvideo` exactly like a streaming leg does — so the camera's node
/// vanishes from the registry while its OWN preview is on screen.
///
/// `Session::held_devices` only sees streaming legs, so before this the engine
/// dropped the camera from `list-devices` for the whole preview, and CeraUI (which
/// asks the engine first) removed the row. Measured on the board: a 12 s window in
/// which the previewed camera was simply gone from the operator's source list, and
/// any hotplug of an UNRELATED device forced the rescan that made it visible.
#[tokio::test]
async fn a_device_the_idle_preview_holds_stays_in_list_devices() {
    if gst::init().is_err() {
        skip!("idle_preview_held_stays_listed: gstreamer init failed");
        return;
    }
    let Some(pipeline) = trivial_idle_pipeline() else {
        skip!("idle_preview_held_stays_listed: missing test elements");
        return;
    };
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let camera = uvc_video("DJIPocket3", "uvc", "video/x-h264");
    *engine.device_registry.lock().unwrap() = registry(vec![camera.clone()]);

    let held = Some(Box::new(camera.clone()));
    let slot = std::sync::Mutex::new(Some((pipeline, held)));
    engine.preview_leg.set_idle_builder(Box::new(move |_id| {
        let (pipeline, held) = slot.lock().expect("slot").take().expect("built once");
        IdleBuildOutcome::Built(pipeline, held)
    }));
    engine.preview_leg.activate(Some("uvc"));

    // libuvc has now detached `uvcvideo`: the node is legitimately gone.
    *engine.device_registry.lock().unwrap() = registry(vec![]);
    let listed = engine.list_devices(None).await.expect("list-devices");
    assert!(
        listed.devices.iter().any(|d| d.input_id == "uvc"),
        "a camera the idle preview holds stays listed, got: {:?}",
        listed
            .devices
            .iter()
            .map(|d| &d.input_id)
            .collect::<Vec<_>>(),
    );

    // Scoping, not suppression: once the preview releases it, an absent device is
    // absent again — a genuine unplug between previews still reports lost.
    engine.preview_leg.deactivate();
    let after = engine.list_devices(None).await.expect("list-devices");
    assert!(
        !after.devices.iter().any(|d| d.input_id == "uvc"),
        "once no preview holds it, an absent device is absent again",
    );
}

/// NEGATIVE CONTROL — the record is keyed on the resolved [`InputKind`], never on
/// "this device is previewing". A v4l2-driven preview keeps its node open, so its
/// disappearance IS a real unplug and must still be reported.
#[tokio::test]
async fn a_v4l2_driven_idle_preview_vouches_for_nothing() {
    if gst::init().is_err() {
        skip!("v4l2_idle_preview_holds_nothing: gstreamer init failed");
        return;
    }
    let Some(pipeline) = trivial_idle_pipeline() else {
        skip!("v4l2_idle_preview_holds_nothing: missing test elements");
        return;
    };
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let dongle = uvc_video("USB Capture", "mjpeg", "image/jpeg");
    *engine.device_registry.lock().unwrap() = registry(vec![dongle]);

    let slot = std::sync::Mutex::new(Some(pipeline));
    engine.preview_leg.set_idle_builder(Box::new(move |_id| {
        IdleBuildOutcome::Built(slot.lock().expect("slot").take().expect("built once"), None)
    }));
    engine.preview_leg.activate(Some("mjpeg"));

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    let listed = engine.list_devices(None).await.expect("list-devices");
    assert!(
        !listed.devices.iter().any(|d| d.input_id == "mjpeg"),
        "a v4l2-driven preview holds nothing, so a vanished node is a real unplug",
    );
    engine.preview_leg.deactivate();
}

/// The idle preview's own fd leak (F16): a v4l2-driven preview keeps `/dev/videoN`
/// open, so when its device is unplugged the engine must release it. On the board this
/// was `fd/44 -> /dev/video1 (deleted)`, retained for the whole process lifetime —
/// `reconcile_idle` rebuilds only on a source CHANGE, and `capture_rebind_tick`
/// returns early with no session, so nothing reconciled the idle preview against
/// device presence at all.
#[test]
fn a_v4l2_idle_preview_is_released_when_its_device_vanishes() {
    if gst::init().is_err() {
        skip!("v4l2_idle_preview_released_on_vanish: gstreamer init failed");
        return;
    }
    let Some(pipeline) = trivial_idle_pipeline() else {
        skip!("v4l2_idle_preview_released_on_vanish: missing test elements");
        return;
    };
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    *engine.device_registry.lock().unwrap() =
        registry(vec![uvc_video("USB Capture", "mjpeg", "image/jpeg")]);

    let slot = std::sync::Mutex::new(Some(pipeline));
    engine.preview_leg.set_idle_builder(Box::new(move |_id| {
        IdleBuildOutcome::Built(slot.lock().expect("slot").take().expect("built once"), None)
    }));
    engine.preview_leg.activate(Some("mjpeg"));
    assert!(engine.preview_leg.has_idle(), "the idle preview is running");

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.preview_idle_vanish_tick();

    assert!(
        !engine.preview_leg.has_idle(),
        "the vanished device's idle preview is torn down, closing its /dev/videoN fd",
    );
    engine.preview_leg.deactivate();
}

/// NEGATIVE CONTROL for the tick above, and the trap it must not fall into: a camera
/// held through libuvc is ABSENT from the registry BY DESIGN — our own open detached
/// `uvcvideo` — and it holds no v4l2 fd to leak. Reading that absence as an unplug
/// would tear down every healthy UVC preview on the board.
#[test]
fn an_idle_preview_holding_its_camera_through_libuvc_survives_the_vanish_tick() {
    if gst::init().is_err() {
        skip!("libuvc_idle_preview_survives_vanish: gstreamer init failed");
        return;
    }
    let Some(pipeline) = trivial_idle_pipeline() else {
        skip!("libuvc_idle_preview_survives_vanish: missing test elements");
        return;
    };
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let camera = uvc_video("DJIPocket3", "uvc", "video/x-h264");
    *engine.device_registry.lock().unwrap() = registry(vec![camera.clone()]);

    let slot = std::sync::Mutex::new(Some((pipeline, Some(Box::new(camera)))));
    engine.preview_leg.set_idle_builder(Box::new(move |_id| {
        let (pipeline, held) = slot.lock().expect("slot").take().expect("built once");
        IdleBuildOutcome::Built(pipeline, held)
    }));
    engine.preview_leg.activate(Some("uvc"));
    assert!(engine.preview_leg.has_idle(), "the idle preview is running");

    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.preview_idle_vanish_tick();

    assert!(
        engine.preview_leg.has_idle(),
        "a libuvc-held camera's absence is the engine's OWN doing, never an unplug",
    );
    engine.preview_leg.deactivate();
}

/// The smallest realizable idle pipeline: the held-device bookkeeping under test
/// is independent of the encode chain, so this avoids depending on an encoder.
fn trivial_idle_pipeline() -> Option<cerastream_core::preview::IdlePreviewPipeline> {
    use cerastream_core::graph::spec::{ElementSpec, GraphSpec, Link};
    use cerastream_core::graph::Role;
    for factory in ["videotestsrc", "appsink"] {
        gst::ElementFactory::find(factory)?;
    }
    let mut spec = GraphSpec::new();
    let src = spec.push(ElementSpec::new("videotestsrc").prop("is-live", "true"));
    let sink = spec.push(
        ElementSpec::new("appsink")
            .named("appsink", Role::ProgramSink)
            .prop("sync", "false"),
    );
    spec.links.push(Link {
        from: src,
        from_pad: None,
        to: sink,
        to_pad: None,
    });
    cerastream_core::preview::IdlePreviewPipeline::realize(&spec).ok()
}

/// The rebind tick used to hold the engine mutex across every rejoin's probe —
/// bounded at `REBIND_PROBE_TIMEOUT` (500 ms) each, processed serially. The facade
/// is built on short `inner` critical sections, so one returning device blocked
/// `list-devices`, the watchdog health read, and every IPC control for the whole
/// window.
///
/// The probe is stood in for by a slow test realizer, which is the same seam the
/// production probe reaches through — so what is timed here is exactly the lock,
/// not GStreamer.
#[test]
fn a_slow_rebind_probe_does_not_block_list_devices_or_the_watchdog() {
    if gst::init().is_err() {
        skip!("a_slow_rebind_probe_does_not_block: gstreamer init failed");
        return;
    }
    const PROBE: Duration = Duration::from_millis(400);
    /// Generous next to `PROBE`: this fails on a HELD lock, never on scheduling.
    const RESPONSIVE: Duration = Duration::from_millis(200);

    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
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

    // Degrade the leg so the next tick has a rejoin to probe.
    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();
    assert!(engine
        .inner
        .lock()
        .session
        .as_ref()
        .is_some_and(|s| s.cameras.is_lost("usb")));

    // The device returns, and its probe is slow.
    let probing = Arc::new(AtomicBool::new(false));
    {
        let probing = Arc::clone(&probing);
        engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            probing.store(true, Ordering::SeqCst);
            std::thread::sleep(PROBE);
            realize_fake_playable(pipeline, switch, id, index).map(Some)
        }));
    }
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);

    let ticker = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || engine.capture_rebind_tick())
    };
    let entered = Instant::now();
    while !probing.load(Ordering::SeqCst) {
        assert!(
            entered.elapsed() < Duration::from_secs(5),
            "the rebind probe never started"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    let asked = Instant::now();
    let devices = engine.list_devices_result();
    let healthy = engine.watchdog_healthy();
    let waited = asked.elapsed();
    assert!(
        probing.load(Ordering::SeqCst) && !ticker.is_finished(),
        "the probe finished before the reads were taken; the timing proves nothing"
    );
    assert!(
        waited < RESPONSIVE,
        "list-devices + the watchdog read waited {waited:?} on a rebind probe holding the engine mutex"
    );
    assert!(healthy, "an idle-liveness session reads healthy");
    assert!(!devices.devices.is_empty(), "the read returned real data");

    ticker.join().expect("the rebind tick finishes");
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("session");
    assert!(
        session.legs.iter().any(|l| l.id == "usb"),
        "and the slow probe's leg still rejoined once it finished"
    );
    assert!(
        !session.cameras.is_lost("usb"),
        "the rejoined device is no longer degraded"
    );
}

/// The other half of moving the probe out of the lock: an answer that arrives for
/// a session which has since been replaced must be DISCARDED, not spliced into
/// whatever is live now.
#[test]
fn a_probe_that_outlives_its_session_is_discarded_rather_than_committed() {
    if gst::init().is_err() {
        skip!("a_probe_that_outlives_its_session: gstreamer init failed");
        return;
    }
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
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

    // While the probe runs, the session is replaced by a DIFFERENT one — exactly
    // what a `stop` or a `change-config` does mid-tick.
    let probing = Arc::new(AtomicBool::new(false));
    {
        let probing = Arc::clone(&probing);
        engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            probing.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            realize_fake_playable(pipeline, switch, id, index).map(Some)
        }));
    }
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    let ticker = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || engine.capture_rebind_tick())
    };
    let entered = Instant::now();
    while !probing.load(Ordering::SeqCst) {
        assert!(
            entered.elapsed() < Duration::from_secs(5),
            "the rebind probe never started"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    {
        let mut inner = engine.inner.lock();
        if let Some(session) = inner.session.as_mut() {
            session.session_id = "cs-replaced".to_string();
            session.cameras.set_lost(&[]);
        }
    }

    ticker.join().expect("the rebind tick finishes");
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("session");
    assert!(
        !session.legs.iter().any(|l| l.id == "usb"),
        "a leg probed for a superseded session must not be spliced into the live one"
    );
}

/// PR #178 follow-up: the switch engine must forget a route it will never see
/// again. Each renumbered replug arrives as a NEW engine id, so without the
/// `remove_source` wiring in `commit_rebind_job` every cycle leaves its old
/// `/dev/videoN` behind for the life of the session.
///
/// This drives the REAL production path — `capture_rebind_tick` → degrade →
/// `plan_rejoins` → `commit_rebind_job` — rather than the engine API directly,
/// which is what makes it the regression guard for the shipped bug.
#[test]
fn renumber_churn_does_not_grow_the_switch_engine() {
    if gst::init().is_err() {
        skip!("renumber_churn_does_not_grow_the_switch_engine: gstreamer init failed");
        return;
    }
    const CYCLES: usize = 25;

    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(realizer_marking(&[]));
    *engine.device_registry.lock().unwrap() = registry(vec![video_with_ids(
        "USB Capture",
        "/dev/video0",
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

    let baseline = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .switch_engine
        .tracked_ids()
        .len();

    for cycle in 0..CYCLES {
        let returning = format!("/dev/video{}", cycle + 1);

        *engine.device_registry.lock().unwrap() = registry(vec![]);
        engine.capture_rebind_tick();

        *engine.device_registry.lock().unwrap() = registry(vec![video_with_ids(
            "USB Capture",
            &returning,
            "0x19f7",
            "0x0080",
        )]);
        engine.capture_rebind_tick();

        let inner = engine.inner.lock();
        let session = inner.session.as_ref().expect("session survives the churn");
        assert!(
            session
                .legs
                .iter()
                .any(|l| l.id == returning && l.is_capture),
            "cycle {cycle}: the renumbered device must rejoin as {returning}",
        );
        let tracked = session.switch_engine.tracked_ids();
        assert_eq!(
            tracked.len(),
            baseline,
            "cycle {cycle}: the switch engine grew — stale ids retained: {tracked:?}",
        );
        assert!(
            tracked.contains(&returning.as_str()),
            "cycle {cycle}: the live route must be tracked: {tracked:?}",
        );
        let superseded = format!("/dev/video{cycle}");
        assert!(
            !tracked.contains(&superseded.as_str()),
            "cycle {cycle}: the superseded route {superseded} must be forgotten: {tracked:?}",
        );
    }

    teardown_live_session(&engine);
}

/// The companion to the test above, and the reason `teardown_capture_leg` does
/// NOT drop its `capture_targets` entry: `plan_rebind_tick` looks that entry up
/// by ROUTE id to build the rejoin job and skips the rejoin when it is missing.
/// The entry is the route's splice-back handle, not a leak — it is released at
/// the one point the route is genuinely replaced.
#[test]
fn teardown_retains_the_capture_target_so_the_route_can_rejoin() {
    if gst::init().is_err() {
        skip!("teardown_retains_the_capture_target: gstreamer init failed");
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

    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().expect("session");
        assert!(
            !session.legs.iter().any(|l| l.id == "/dev/video1"),
            "the vanished leg is torn out",
        );
        assert!(
            session.capture_targets.contains_key("/dev/video1"),
            "the torn-down route keeps its capture target: plan_rebind_tick needs it \
             to build the rejoin job and skips the rejoin without it",
        );
    }

    *engine.device_registry.lock().unwrap() = registry(vec![video_with_ids(
        "USB Capture",
        "/dev/video2",
        "0x19f7",
        "0x0080",
    )]);
    engine.capture_rebind_tick();

    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().expect("session");
        assert!(
            session
                .legs
                .iter()
                .any(|l| l.id == "/dev/video2" && l.is_capture),
            "the retained target is what lets the renumbered route rejoin",
        );
        assert!(
            !session.capture_targets.contains_key("/dev/video1"),
            "the replaced route's target IS released once the route is superseded",
        );
        assert!(
            session.capture_targets.contains_key("/dev/video2"),
            "the live route owns a target",
        );
    }

    teardown_live_session(&engine);
}

// === composition: a primary signal loss is ONE fault, not one per leg ===
//
// Reproduces the 2026-09-19 board defect (physical HDMI unplug during an
// HDMI+BRIO composition session, 2/2 runs). `rgacompositor` refuses the frame
// (`no 2D compositor available for rgacompositor: sink_0 has no primary frame`)
// and returns `GST_FLOW_NOT_NEGOTIATED`; GstAggregator then latches that flow
// return on EVERY sink pad (`gstaggregator.c:1540-1551`), so the untouched
// secondary leg posts its own `Internal data stream error` moments later.
//
// Two defects followed from that, and these tests pin both:
//   1. the secondary's follow-on error was read as an independent BRIO failure
//      and the physically-untouched camera was torn out and reported unavailable;
//   2. the composition PRIMARY was dispositioned `Surface`, so it never entered
//      the lost cameras — and `plan_rejoins` only ever looks there. An onboard
//      HDMI-RX never leaves the device registry either (losing cable signal is
//      not a device-vanish event), so `reconcile_capture_legs` could not see it
//      as torn down. The primary sat in exactly the untracked limbo this module
//      was written to abolish, and the session never recovered.

/// Put the two-capture-leg session `streaming_engine` built into the COMPOSITION
/// shape the board runs: `primary` on `sink_0`, `secondary` on `sink_1`, both
/// feeding one compositor.
///
/// The legs stay on the `fallbackswitch` the fake realizer spliced them onto.
/// That is deliberate: what is under test is the CONTROL-PLANE state the
/// bus-error router reads (`mode`, `composition`, `legs`, `cameras`), and
/// an `identity` named like the real element is a faithful stand-in for
/// "the object a compositor refusal names as its message `src`". The aggregator's
/// own pad arithmetic belongs to GStreamer and is exercised on hardware.
fn make_composition(engine: &Engine, primary: &str, secondary: &str) -> gst::Element {
    let compositor = gst::ElementFactory::make("identity")
        .name("video_compositor")
        .build()
        .expect("identity stands in for the compositor element");
    let mut inner = engine.inner.lock();
    let session = inner.session.as_mut().expect("a live session");
    session.mode = SessionMode::Composition;
    session.active = primary.to_string();
    session.composition = Some(CompositionSession::new(
        compositor.clone(),
        primary.to_string(),
        CompositionConfig {
            rect: None,
            secondary_input_id: secondary.to_string(),
            layout: CompositionLayout::PipTopRight,
            alpha: None,
        },
    ));
    compositor
}

/// The exact compositor refusal the board logged, 2/2 runs.
const COMPOSITOR_REFUSAL: &str =
    "no 2D compositor available for rgacompositor: sink_0 has no primary frame";

/// The follow-on error GstAggregator forces out of every OTHER leg once it has
/// latched `NOT_NEGOTIATED` on all of its sink pads.
const CASCADE: &str = "Internal data stream error.";

#[test]
fn composition_fault_and_source_change_share_a_dispatch_without_losing_recovery() {
    use super::capture::hdmirx::node::SourceChanges;
    gst::init().unwrap();
    for (failed, changed, expected) in [
        ("front", "rear", &["front", "rear"][..]),
        ("compositor", "rear", &["front", "rear"][..]),
        ("front", "front", &["front"][..]),
        // The secondary's bus error can be the aggregator's cascade.
        ("rear", "front", &["front"][..]),
        ("rear", "rear", &["rear"][..]),
    ] {
        let (engine, mut rx) = streaming_engine(vec![
            DiscoveredDevice::video("front", "front"),
            DiscoveredDevice::video("rear", "rear"),
        ]);
        let compositor = make_composition(&engine, "front", "rear");
        let source = if failed == "compositor" {
            compositor
        } else {
            leg_head_element(&engine, failed)
        };
        {
            let mut inner = engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            session.switch = None;
            session.rebind.as_mut().unwrap().source_changes.insert(
                changed.into(),
                Arc::new(SourceChanges::Mock(AtomicBool::new(true))),
            );
            intend_layout(&mut inner);
        }
        let reasons = route_bus_error(&engine, &mut rx, &source, "select timeout");
        let (down, lost, cause) = {
            let mut inner = engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            let composition = session.composition.as_mut().unwrap();
            let down = composition.is_down();
            if down {
                composition
                    .mark_down_since(Instant::now().checked_sub(Duration::from_secs(3)).unwrap());
            }
            let cause = session
                .rebind
                .as_ref()
                .unwrap()
                .capture_causes
                .get(changed)
                .copied();
            (down, session.cameras.lost(), cause)
        };
        engine.composition_suspend_tick();
        let queued = engine.inner.lock().intent.pending.is_some();
        teardown_live_session(&engine);
        let primary = expected.contains(&"front");
        assert_eq!(
            (down, queued),
            (primary, primary),
            "error={failed} change={changed} lost={lost:?} reasons={reasons:?}"
        );
        assert_eq!(lost, expected, "error={failed} change={changed}");
        assert_eq!(cause, Some(CaptureCause::SourceChanged));
        assert_eq!(reasons.len(), expected.len(), "{reasons:?}");
        for id in expected {
            assert_eq!(
                reasons.iter().filter(|r| r.contains(id)).count(),
                1,
                "{reasons:?}"
            );
        }
    }
}

/// The network and the compositor fail together. The refusal is still the one loss of the main
/// camera, so its cascade does not blame the inset. What the transport reports keeps its name.
#[test]
fn a_compositor_refusal_during_an_outage_is_still_one_main_loss() {
    gst::init().unwrap();
    let (engine, _rx) = streaming_engine(vec![
        DiscoveredDevice::video("front", "front"),
        DiscoveredDevice::video("rear", "rear"),
    ]);
    let compositor = make_composition(&engine, "front", "rear");
    let inset = leg_head_element(&engine, "rear");
    let mux = gst::ElementFactory::make("identity")
        .name("mux")
        .build()
        .unwrap();
    {
        let mut inner = engine.inner.lock();
        intend_layout(&mut inner);
        let session = inner.session.as_mut().unwrap();
        session.egress.down.store(true, Ordering::SeqCst);
    }
    let router = CaptureErrorRouter::live(Arc::clone(&engine.inner));
    let told = |src: Option<&gst::Element>, message: &str| {
        let events = router.route_events(src.map(|src| src.upcast_ref()), message);
        let told = events.into_iter().map(|event| match event {
            Event::Error { code, reason, .. } => (code, reason.unwrap()),
            other => panic!("{other:?}"),
        });
        told.collect::<Vec<_>>()
    };
    let lost = || {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let down = session.composition.as_ref().unwrap().is_down();
        (down, session.cameras.lost())
    };
    for src in [Some(&mux), None] {
        let transport = (ProcessErrorCode::SrtConnectionLost, CASCADE.to_owned());
        assert_eq!(told(src, CASCADE), [transport]);
        assert_eq!(lost(), (false, Vec::new()));
    }

    let refusal = told(Some(&compositor), COMPOSITOR_REFUSAL);
    assert_eq!(told(Some(&inset), CASCADE), []);
    assert_eq!(lost(), (true, vec!["front".to_owned()]), "{refusal:?}");
    assert!(
        matches!(&refusal[..], [(code, why)]
            if *code != ProcessErrorCode::SrtConnectionLost && why.contains("front")),
        "{refusal:?}"
    );
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        assert!(session.legs.iter().any(|leg| leg.id == "rear"));
        let since = Instant::now().checked_sub(Duration::from_secs(3)).unwrap();
        session.composition.as_mut().unwrap().mark_down_since(since);
    }
    engine.composition_suspend_tick();
    assert!(engine.inner.lock().intent.pending.is_some());
    teardown_live_session(&engine);
}

/// The operator's own settings name `front` with `rear` as its inset.
fn intend_layout(inner: &mut super::Inner) {
    let mut start = capture_start_params();
    start.input_id = Some("front".into());
    start.composition = Some(CompositionConfig {
        secondary_input_id: "rear".into(),
        layout: CompositionLayout::PipTopRight,
        alpha: None,
        rect: None,
    });
    inner.intent.on_operator_start(start.clone());
    inner.current_params = Some(start);
}

/// SYMPTOM 1 (misattribution). The HDMI primary loses signal; the compositor
/// refuses the frame and the physically-untouched BRIO secondary posts the
/// cascade error the aggregator forced on it. The secondary must survive: it is
/// not torn out of the graph, not recorded degraded, and never reported to the
/// operator as an unavailable capture input.
#[test]
fn a_composition_primary_loss_does_not_report_the_untouched_secondary_as_failed() {
    if gst::init().is_err() {
        skip!("composition_primary_loss_untouched_secondary: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let compositor = make_composition(&engine, "/dev/video0", "/dev/video1");
    let secondary_head = leg_head_element(&engine, "/dev/video1");

    // The board's order: the compositor refuses FIRST (it is the element that
    // discovers the missing primary frame), then the aggregator's latch forces
    // the untouched secondary leg to post its own error.
    let reasons = route_bus_error(&engine, &mut rx, &compositor, COMPOSITOR_REFUSAL);
    let cascade = route_bus_error(&engine, &mut rx, &secondary_head, CASCADE);

    assert!(
        cascade.is_empty(),
        "the aggregator's forced follow-on error is a consequence of a fault the \
         operator has already been told about, so it publishes nothing, got: {cascade:?}",
    );

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.legs.iter().any(|l| l.id == "/dev/video1"),
        "the untouched secondary must stay spliced — the aggregator's latch is a \
         consequence of the primary loss, not a BRIO failure",
    );
    assert!(
        !session.cameras.is_lost("/dev/video1"),
        "the untouched secondary must not be recorded degraded, got {:?}",
        session.cameras.lost(),
    );
    drop(inner);
    assert!(
        !reasons.iter().any(|r| r.contains("/dev/video1")),
        "no operator notice may name the physically-untouched secondary, got: {reasons:?}",
    );
    assert!(
        reasons.iter().any(|r| r.contains("/dev/video0")),
        "the fault must be attributed to the primary that actually broke, got: {reasons:?}",
    );

    teardown_live_session(&engine);
}

/// SYMPTOM 2 (non-recovery). The composition primary must be RECORDED degraded,
/// because the lost cameras are the only input to `plan_rejoins` — without the
/// record there is no path back for a device that never leaves the registry, and
/// the session stays dead through the cable's return (observed 2/2 on the board:
/// `pipeline_playing: false` and `frames_emitted` frozen, forever).
#[test]
fn a_composition_primary_loss_is_recorded_so_the_rejoin_loop_can_recover_it() {
    if gst::init().is_err() {
        skip!("composition_primary_loss_is_recorded: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let compositor = make_composition(&engine, "/dev/video0", "/dev/video1");

    let reasons = route_bus_error(&engine, &mut rx, &compositor, COMPOSITOR_REFUSAL);

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.cameras.is_lost("/dev/video0"),
        "the composition primary must be recorded degraded so capture_rebind_tick \
         owns its recovery, got {:?}",
        session.cameras.lost(),
    );
    assert!(
        !session.legs.iter().any(|l| l.id == "/dev/video0"),
        "and torn out of the graph, so its rejoin probe can open the device",
    );
    drop(inner);
    assert!(
        !reasons.iter().any(|r| r == COMPOSITOR_REFUSAL),
        "the raw compositor string must not reach the operator, got: {reasons:?}",
    );

    teardown_live_session(&engine);
}

/// The primary's own `v4l2src` may error before the compositor notices the gap.
/// Both orderings are the same fault and must reach the same recorded state.
#[test]
fn a_composition_primary_leg_error_is_the_same_fault_as_a_compositor_refusal() {
    if gst::init().is_err() {
        skip!("composition_primary_leg_error_same_fault: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let _compositor = make_composition(&engine, "/dev/video0", "/dev/video1");
    let primary_head = leg_head_element(&engine, "/dev/video0");
    let secondary_head = leg_head_element(&engine, "/dev/video1");

    let mut reasons = route_bus_error(&engine, &mut rx, &primary_head, "select timeout");
    reasons.extend(route_bus_error(&engine, &mut rx, &secondary_head, CASCADE));

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.cameras.is_lost("/dev/video0"),
        "the primary is recorded degraded whichever element reports first",
    );
    assert!(
        !session.cameras.is_lost("/dev/video1"),
        "and the secondary is still not a casualty, got {:?}",
        session.cameras.lost(),
    );
}

/// NEGATIVE CONTROL — the documented secondary-only behaviour must NOT change.
/// `sink_1` is an overlay: when the BRIO alone fails while the primary is healthy,
/// the secondary degrades and the composition continues primary-only.
#[test]
fn a_secondary_only_failure_in_a_healthy_composition_still_degrades_the_secondary() {
    if gst::init().is_err() {
        skip!("secondary_only_failure_still_degrades: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let _compositor = make_composition(&engine, "/dev/video0", "/dev/video1");
    let secondary_head = leg_head_element(&engine, "/dev/video1");

    let reasons = route_bus_error(&engine, &mut rx, &secondary_head, "Device disconnected");

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.cameras.is_lost("/dev/video1"),
        "a genuine secondary-only failure still degrades the secondary",
    );
    assert!(
        session.legs.iter().any(|l| l.id == "/dev/video0"),
        "and the primary keeps the composition alive",
    );
    drop(inner);
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("/dev/video1") && r.contains("streaming continues")),
        "the operator gets the calm secondary notice, got: {reasons:?}",
    );

    teardown_live_session(&engine);
}

/// NEGATIVE CONTROL — an error that belongs to the encode/mux/transport tail is
/// NOT a composition fault. Swallowing it would hide a genuine engine failure
/// behind a capture-recovery loop that can never fix it.
#[test]
fn a_non_capture_error_in_a_composition_session_still_surfaces() {
    if gst::init().is_err() {
        skip!("non_capture_error_in_composition_surfaces: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let _compositor = make_composition(&engine, "/dev/video0", "/dev/video1");
    let encoder = gst::ElementFactory::make("identity")
        .name("venc_kbps")
        .build()
        .expect("an encoder stand-in");

    let raw = "Could not initialise the encoder";
    let reasons = route_bus_error(&engine, &mut rx, &encoder, raw);

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.cameras.lost().is_empty(),
        "an encoder failure degrades no capture leg, got {:?}",
        session.cameras.lost(),
    );
    assert_eq!(
        session.legs.iter().filter(|l| l.is_capture).count(),
        2,
        "and tears no capture leg down",
    );
    drop(inner);
    assert!(
        reasons.iter().any(|r| r == raw),
        "the raw engine error still reaches the operator, got: {reasons:?}",
    );

    teardown_live_session(&engine);
}

/// SYMPTOM 2, the other half: the primary's return must actually put the
/// composition back together. The rejoin clears the latch AND queues the
/// secondary for rebuild — its aggregator pad is still latched at
/// `NOT_NEGOTIATED` and its source task already stopped, so a composition left
/// with only a fresh primary would refuse the very next frame again.
#[test]
fn a_composition_primary_rejoin_clears_the_latch_and_rebuilds_the_stale_secondary() {
    if gst::init().is_err() {
        skip!("composition_primary_rejoin_rebuilds_secondary: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let compositor = make_composition(&engine, "/dev/video0", "/dev/video1");
    route_bus_error(&engine, &mut rx, &compositor, COMPOSITOR_REFUSAL);

    // The cable is back: /dev/video0 never left the registry, so the rejoin loop
    // is the only thing that can rebuild it.
    engine.capture_rebind_tick();

    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().expect("a live session");
        assert!(
            session.legs.iter().any(|l| l.id == "/dev/video0"),
            "the primary is spliced back into the composition",
        );
        assert!(
            !session
                .composition
                .as_ref()
                .expect("a composition session")
                .is_down(),
            "and the composition latch is cleared",
        );
        assert!(
            session.cameras.is_lost("/dev/video1"),
            "the stale secondary is queued for rebuild, got {:?}",
            session.cameras.lost(),
        );
        assert!(
            !session.legs.iter().any(|l| l.id == "/dev/video1"),
            "and its latched leg is out of the graph",
        );
    }

    engine.capture_rebind_tick();

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.cameras.lost().is_empty(),
        "the next tick restores the secondary, got {:?}",
        session.cameras.lost(),
    );
    assert_eq!(
        session.legs.iter().filter(|l| l.is_capture).count(),
        2,
        "both composition inputs are live again",
    );
    drop(inner);

    teardown_live_session(&engine);
}

/// The latch must be an EPISODE, not a permanent mute: once the composition has
/// recovered, a genuine secondary-only failure is an independent event again.
#[test]
fn the_composition_latch_is_cleared_so_a_later_secondary_failure_still_degrades() {
    if gst::init().is_err() {
        skip!("composition_latch_is_cleared: gstreamer init failed");
        return;
    }
    let (engine, mut rx) = streaming_engine(vec![
        DiscoveredDevice::video("HDMI", "/dev/video0"),
        DiscoveredDevice::video("BRIO", "/dev/video1"),
    ]);
    let compositor = make_composition(&engine, "/dev/video0", "/dev/video1");
    route_bus_error(&engine, &mut rx, &compositor, COMPOSITOR_REFUSAL);
    engine.capture_rebind_tick();
    engine.capture_rebind_tick();

    let secondary_head = leg_head_element(&engine, "/dev/video1");
    let reasons = route_bus_error(&engine, &mut rx, &secondary_head, "Device disconnected");

    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    assert!(
        session.cameras.is_lost("/dev/video1"),
        "a genuine secondary failure after recovery degrades again, got {:?}",
        session.cameras.lost(),
    );
    drop(inner);
    assert!(
        reasons.iter().any(|r| r.contains("/dev/video1")),
        "and is reported, got: {reasons:?}",
    );

    teardown_live_session(&engine);
}
